use super::*;

fn module_name_rc(path: &Path) -> Rc<NativeSymbolPath> {
    NativeSymbolPath::shared(crate::path_to_name(path))
}

#[cfg(target_os = "linux")]
fn linked_resolved_image(path: &Path, image_base: ModuleImageBase) -> ResolvedImage<'_> {
    ResolvedImage {
        path,
        source: ResolvedImageSource::LogicalPath,
        logical_path_allowed: OnceCell::new(),
        image_base,
        svma: 0,
        backing: MappingBacking::Linked,
        file_identity: None,
        captured_build_id: CapturedBuildId::Uncaptured,
        captured_memory_symbols: None,
        module_offset: 0,
        module_name: module_name_rc(path),
        is_python_runtime: false,
    }
}

#[test]
fn symbol_cache_values_stay_compact() {
    assert_eq!(std::mem::size_of::<SymbolsRc>(), 24);
    assert_eq!(std::mem::size_of::<NativeSymbolRef>(), 8);
    assert_eq!(std::mem::size_of::<Option<Rc<[NativeSymbolRef]>>>(), 16);
    assert_eq!(std::mem::size_of::<ModuleMetadata>(), 24);
}

#[test]
fn unresolved_module_offsets_fall_back_to_mapping_start() -> crate::Result<()> {
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    let mut module = test_sym_module_with_range("/tmp/libpending.so", 0x5000..0x6000);
    module.image_base = None;
    symbolizer.set_modules(vec![module]);

    let module = symbolizer
        .module_for_address(0x5234)
        .expect("mapped module");
    assert_eq!(module.offset(0x5234), None);
    let frame = crate::NativeFrame {
        pc: 0x5234,
        resolution: crate::NativeFrameResolution::Module(module),
        is_python_runtime: false,
        kind: crate::NativeFrameKind::Native,
    };
    assert_eq!(frame.offset_with_origin(), None);
    let expected_module: Rc<str> = Rc::from("/tmp/libpending.so");
    assert_eq!(
        frame.unresolved_identity(),
        crate::UnresolvedFrameIdentity::ModuleOffset {
            module: &expected_module,
            offset: 0x234,
        }
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn ambiguous_images_do_not_attach_module_fallbacks() -> crate::Result<()> {
    let path = "/tmp/libambiguous.so";
    let linked = test_sym_module_with_range(path, 0x1000..0x2000);
    let mut deleted = test_sym_module_with_range(path, 0x5000..0x6000);
    deleted.backing = MappingBacking::Deleted;

    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.set_modules(vec![linked, deleted]);

    assert!(symbolizer.module_for_address(0x1234).is_none());
    assert!(symbolizer.module_for_address(0x5234).is_none());
    Ok(())
}

#[test]
fn unresolved_module_identity_distinguishes_equal_basenames() -> crate::Result<()> {
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    let module = |path, start| {
        SymModule::new(
            PathBuf::from(path),
            start..start + 0x1000,
            Some((start, 0)),
            true,
            false,
        )
    };
    symbolizer.set_modules(vec![
        module("/plugins/a/libplugin.so", 0x1000),
        module("/plugins/b/libplugin.so", 0x5000),
    ]);

    let frame = |pc| crate::NativeFrame {
        pc,
        resolution: crate::NativeFrameResolution::Module(
            symbolizer.module_for_address(pc).expect("mapped module"),
        ),
        is_python_runtime: false,
        kind: crate::NativeFrameKind::Native,
    };
    let first = frame(0x1234);
    let second = frame(0x5234);

    assert_eq!(first.module_name(), second.module_name());
    assert_ne!(first.unresolved_identity(), second.unresolved_identity());
    Ok(())
}

#[cfg(unix)]
#[test]
fn unresolved_module_identity_distinguishes_non_utf8_paths() {
    use std::os::unix::ffi::OsStringExt;

    let first = PathBuf::from(std::ffi::OsString::from_vec(
        b"/plugins/\x80/libplugin.so".to_vec(),
    ));
    let second = PathBuf::from(std::ffi::OsString::from_vec(
        b"/plugins/\x81/libplugin.so".to_vec(),
    ));

    assert_eq!(first.to_string_lossy(), second.to_string_lossy());

    let mut symbolizer = SymbolizerWrapper::new(0).unwrap();
    symbolizer.set_modules(vec![
        SymModule::new(first, 0x1000..0x2000, Some((0x1000, 0)), true, false),
        SymModule::new(second, 0x5000..0x6000, Some((0x5000, 0)), true, false),
    ]);
    let frame = |pc| crate::NativeFrame {
        pc,
        resolution: crate::NativeFrameResolution::Module(
            symbolizer.module_for_address(pc).expect("mapped module"),
        ),
        is_python_runtime: false,
        kind: crate::NativeFrameKind::Native,
    };

    assert_ne!(
        frame(0x1234).unresolved_identity(),
        frame(0x5234).unresolved_identity()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn recovery_header_avma_returns_image_base_avma_for_pie_and_non_pie() {
    // PIE: base_svma 0, loaded anywhere.
    assert_eq!(
        recovery_header_avma(ModuleImageBase::new(0x7faff0c00000, 0)),
        0x7faff0c00000,
    );
    // Non-PIE ET_EXEC: base_svma is the first PT_LOAD's fixed p_vaddr.
    assert_eq!(
        recovery_header_avma(ModuleImageBase::new(0x400000, 0x400000)),
        0x400000,
    );
}

#[cfg(target_os = "linux")]
fn deleted_image_symbolizer() -> crate::Result<(SymbolizerWrapper, PathBuf)> {
    let path = PathBuf::from("/chronon-test/deleted-native-image.so");
    assert!(!path.exists());
    let mut symbolizer = SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Full)?;
    symbolizer.set_modules(vec![SymModule {
        path: path.clone(),
        avma_range: 0x1000..0x2000,
        image_base: Some(ModuleImageBase::new(0x1000, 0)),
        is_executable: true,
        backing: MappingBacking::Deleted,
        file_identity: None,
        captured_build_id: CapturedBuildId::Uncaptured,
        captured_memory_symbols: None,
        is_python_runtime: false,
    }]);
    Ok((symbolizer, path))
}

#[cfg(target_os = "linux")]
#[test]
fn lazy_lookup_keeps_memory_backed_recovery() -> crate::Result<()> {
    let (mut symbolizer, path) = deleted_image_symbolizer()?;
    assert!(!symbolizer.symbol_map_attempted(&path));

    let mut results = Vec::new();
    symbolizer.symbolize_batch_into(&[0x1234], &mut results);

    let state = symbolizer
        .image_states
        .get(&path)
        .expect("address lookup should attempt memory-backed recovery");
    assert!(state.symbol_map.is_attempted());
    assert!(state.function_symbols.is_attempted());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn completed_memory_symbol_recovery_is_not_retried() -> crate::Result<()> {
    let path = PathBuf::from("/chronon-test/missing-native-image.so");
    let mut symbolizer = SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Full)?;
    symbolizer.update_image_state(&path, |state| {
        state.memory_symbol_map = AttemptState::Complete;
    });
    let image = linked_resolved_image(&path, ModuleImageBase::new(0x1000, 0));

    symbolizer.ensure_memory_symbol_map(&image);

    assert!(!symbolizer.image_states[&path].symbol_map.is_attempted());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn test_mem_sym_table_lookup_covers_ranges() {
    use crate::linux::elf_loader::{MemFuncSym, MemFuncSyms};
    let mut names = Vec::new();
    let mut mk = |svma_start, size, name: &str| {
        let start = u32::try_from(names.len()).expect("test string table fits in u32");
        names.extend_from_slice(name.as_bytes());
        let end = u32::try_from(names.len()).expect("test string table fits in u32");
        MemFuncSym {
            address: svma_start..svma_start + size,
            name: start..end,
        }
    };
    let funcs = vec![
        mk(0x2000, 0x40, "two"),
        mk(0x1000, 0x80, "one"),
        mk(0x1500, 0, "gap"),
    ];
    let table = MemSymTable::build(&MemFuncSyms {
        funcs,
        names: names.into_boxed_slice(),
    })
    .expect("non-empty table");

    assert_eq!(table.lookup(0x1000), Some("one"));
    assert_eq!(table.lookup(0x107f), Some("one"));
    assert_eq!(table.lookup(0x1080), None);
    assert_eq!(table.lookup(0x1500), Some("gap"));
    assert_eq!(table.lookup(0x1fff), Some("gap"));
    assert_eq!(table.lookup(0x2010), Some("two"));
    assert_eq!(table.lookup(0x3000), None);
    assert!(MemSymTable::build(&MemFuncSyms {
        funcs: Vec::new(),
        names: Box::default(),
    })
    .is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn later_captured_symbols_replace_a_failed_lookup() -> crate::Result<()> {
    use crate::linux::elf_loader::{MemFuncSym, MemFuncSyms};

    let path = PathBuf::from("/chronon-test/liblate-capture.so");
    let mut first = SymModule::new(path.clone(), 0x1000..0x2000, Some((0x1000, 0)), true, false);
    first.backing = MappingBacking::Deleted;
    first.captured_build_id = CapturedBuildId::Missing;

    let mut symbolizer = SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Dynsym)?;
    symbolizer.set_modules(vec![first.clone()]);
    assert!(symbolize_two(&mut symbolizer, [0x1001, 0x1001])[0].is_none());
    assert!(symbolizer.image_states[&path]
        .function_symbols
        .is_attempted());

    let mut second = first;
    second.set_captured_memory_symbols(MemFuncSyms {
        funcs: vec![MemFuncSym {
            address: 0..8,
            name: 0..4,
        }],
        names: Box::from(&b"late"[..]),
    });
    symbolizer.update_modules_for_path(&path, vec![second].into_boxed_slice());

    let recovered = symbolize_two(&mut symbolizer, [0x1001, 0x1001])[0].clone();
    assert_eq!(
        recovered.as_ref().map(|symbol| symbol.name.as_ref()),
        Some("late")
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn owned_symbol_names_are_copied_after_address_deduplication() {
    let table = MemSymTable::from_entries(vec![
        (0x2000, 0x20, "later"),
        (0x1000, 0x20, "z_alias"),
        (0x1000, 0, "kept"),
    ])
    .unwrap();

    assert_eq!(table.lookup(0x1000), Some("kept"));
    assert_eq!(table.lookup(0x1fff), Some("kept"));
    assert_eq!(table.lookup(0x2000), Some("later"));
    match &table.names {
        SymbolNames::Owned(names) => assert_eq!(names.len(), "keptlater".len()),
        SymbolNames::Mapped(_) => panic!("from_entries must own its names"),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn merging_subset_tables_preserves_the_first_table() {
    let first =
        MemSymTable::from_entries(vec![(0x1000, 0x1010, "first"), (0x2000, 0x2010, "second")])
            .unwrap();
    let subset = MemSymTable::from_entries(vec![(0x1000, 0x1010, "ignored")]).unwrap();

    let merged = MemSymTable::merge(vec![first, subset]).unwrap();

    assert_eq!(merged.lookup(0x1000), Some("first"));
    assert_eq!(merged.lookup(0x2000), Some("second"));
}

#[cfg(target_os = "linux")]
#[test]
fn symbol_entries_use_the_narrowest_lossless_layout() {
    assert_eq!(std::mem::size_of::<MemSymEntry>(), 16);
    assert_eq!(std::mem::size_of::<SymEntry<u64>>(), 24);

    let high = 0x1_0000_0000u64;
    let table =
        MemSymTable::from_entries(vec![(0x1000, 0x1010, "low"), (high, high + 0x10, "high")])
            .unwrap();

    assert!(!table.is_compact());
    assert_eq!(table.lookup(0x1000), Some("low"));
    assert_eq!(table.lookup(high + 4), Some("high"));
    assert_eq!(table.lookup(high + 0x10), None);

    let compact = MemSymTable::from_entries(vec![(0x1000, 0x1010, "low")]).unwrap();
    assert!(compact.is_compact());
    assert_eq!(compact.lookup(0x1000), Some("low"));
    assert_eq!(compact.lookup(0x1010), None);
    let start = u64::from(u32::MAX);
    let table = MemSymTable::from_entries(vec![(start, start, "top")]).expect("non-empty table");
    assert!(!table.is_compact());
    assert_eq!(table.lookup(start), Some("top"));
}

#[cfg(target_os = "linux")]
#[test]
fn jit_symbol_lookup_honors_ranges_and_offsets() -> crate::Result<()> {
    // GIVEN
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    let symbol = |range, name: &str| JitSymbol {
        range,
        name: Some(name.into()),
        module: "[jit-0x1]".into(),
    };
    symbolizer.set_jit_symbols(vec![
        symbol(0x1000..0x1200, "outer"),
        symbol(0x1080..0x1100, "inner"),
    ]);

    // WHEN
    let symbols = symbolizer.find_jit_symbol(0x10a0).expect("inner hit");
    let outer = symbolizer.find_jit_symbol(0x1150).expect("outer hit");

    // THEN
    assert_eq!(symbols.len(), 1);
    assert_eq!(&*symbols[0].name, "inner");
    assert_eq!(symbols[0].offset, 0x20);
    assert_eq!(
        symbols[0].offset_origin,
        Some(chronon_process::NativeOffsetOrigin::Function)
    );
    assert_eq!(&*outer[0].name, "outer");
    assert!(outer.ptr_eq(&symbolizer.find_jit_symbol(0x1150).expect("cached hit")));
    assert!(symbolizer.find_jit_symbol(0x0fff).is_none());
    Ok(())
}

fn test_sym_module_with_range(path: &str, avma_range: Range<u64>) -> SymModule {
    SymModule::new(PathBuf::from(path), avma_range, Some((0, 0)), true, false)
}

#[test]
fn lazy_lookup_loads_only_addressed_image_and_reuses_map() -> crate::Result<()> {
    use wholesym::SymbolManagerConfig;

    let used = std::env::current_exe().expect("test binary path");
    let unused = PathBuf::from("/bin/sh");
    assert!(unused.exists(), "test requires /bin/sh");

    let mut symbolizer = SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Full)?;
    // Keep this regression test independent of DEBUGINFOD_URLS and macOS
    // Spotlight state. The test executable contains its own symbol data.
    symbolizer.symbol_manager = Some(SymbolManager::with_config(SymbolManagerConfig::new()));
    symbolizer.set_modules(vec![
        test_sym_module_with_range(
            used.to_str().expect("UTF-8 test binary path"),
            0x1000..0x2000,
        ),
        test_sym_module_with_range("/bin/sh", 0x3000..0x4000),
    ]);
    assert!(!symbolizer.symbol_map_attempted(&used));
    assert!(!symbolizer.symbol_map_attempted(&unused));

    let mut first_results = Vec::new();
    symbolizer.symbolize_batch_into(&[0x1234], &mut first_results);
    assert_eq!(first_results.len(), 1);
    assert!(symbolizer.symbol_map_attempted(&used));
    let first_map = symbolizer.image_states[&used]
        .symbol_map
        .get()
        .expect("wholesym should load the current test executable")
        .clone();

    let mut retry_results = Vec::new();
    symbolizer.symbolize_batch_into(&[0x1235], &mut retry_results);
    assert_eq!(retry_results.len(), 1);
    let retry_map = symbolizer.image_states[&used]
        .symbol_map
        .get()
        .expect("loaded map should remain cached");
    assert!(Rc::ptr_eq(&first_map, retry_map));
    assert!(!symbolizer.symbol_map_attempted(&unused));
    #[cfg(target_os = "linux")]
    {
        let resolve = || panic!("cached symbol loaders reopened the image");
        let mut image = linked_resolved_image(&used, ModuleImageBase::new(0, 0));
        image.source = ResolvedImageSource::Deferred(&resolve);
        let _ = PlatformBackend::resolve(&mut symbolizer, &image);
    }
    Ok(())
}

#[test]
fn shared_symbol_maps_reuse_one_load_across_processes() -> crate::Result<()> {
    // The real binary is a convenient image that is guaranteed to exist and
    // to have something loadable for wholesym.
    let path = std::env::current_exe().expect("test binary path");
    let shared = SharedSymbolMaps::new();

    let mut first = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
    first.ensure_symbol_map_loaded(&path, &path, true);
    let loaded_by_first = first.image_states[&path].symbol_map.get().cloned();

    let mut second = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
    second.ensure_symbol_map_loaded(&path, &path, true);
    let loaded_by_second = second.image_states[&path].symbol_map.get().cloned();

    match (loaded_by_first, loaded_by_second) {
        (Some(a), Some(b)) => {
            assert!(
                Rc::ptr_eq(&a, &b),
                "second symbolizer should reuse the first symbolizer's map"
            );
            assert_eq!(shared.live_map_count(), 1);
        }
        // wholesym could not load this image here; sharing is untestable.
        _ => assert_eq!(shared.live_map_count(), 0),
    }
    Ok(())
}

#[test]
fn shared_symbol_maps_release_maps_once_every_holder_drops() -> crate::Result<()> {
    let path = std::env::current_exe().expect("test binary path");
    let shared = SharedSymbolMaps::new();

    let mut symbolizer = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
    symbolizer.ensure_symbol_map_loaded(&path, &path, true);
    drop(symbolizer);

    // Entries are weak, so nothing is retained on the cache's behalf.
    assert_eq!(shared.live_map_count(), 0);
    Ok(())
}

#[test]
fn shared_symbol_maps_do_not_cache_load_failures() -> crate::Result<()> {
    let root = tempfile::tempdir().expect("temp dir");
    let path = root.path().join("invalid-image");
    std::fs::write(&path, b"not an object file").expect("write invalid image");
    let shared = SharedSymbolMaps::new();

    let mut symbolizer = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
    symbolizer.ensure_symbol_map_loaded(&path, &path, true);

    assert!(symbolizer.image_states[&path].symbol_map.get().is_none());
    assert!(shared.0.borrow().maps.is_empty());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn shared_symbol_maps_key_detached_debug_files_by_load_path() -> crate::Result<()> {
    use wholesym::SymbolManagerConfig;

    if !tools_available(&["cc", "objcopy", "strip"]) {
        return Ok(());
    }
    let root = tempfile::tempdir().expect("temp dir");
    let (_, module) =
        compile_symbol_fixture(root.path(), &["-O0", "-g", FIXTURE_BUILD_ID_LINKER_ARG]);
    let detached = root.path().join("detached.debug");
    add_detached_debug_file(&module, &detached);
    let second_module = root.path().join("second-libfixture.so");
    std::fs::copy(&module, &second_module).expect("copy linked image");
    let debug_root = root.path().join("debug-root");
    install_build_id_debug(&debug_root, &detached);
    let shared = SharedSymbolMaps::new();

    let make_symbolizer = || -> crate::Result<SymbolizerWrapper> {
        let mut symbolizer = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
        symbolizer.local_debug_dirs = vec![debug_root.clone()].into_boxed_slice();
        symbolizer.symbol_manager = Some(SymbolManager::with_config(SymbolManagerConfig::new()));
        Ok(symbolizer)
    };
    let mut first = make_symbolizer()?;
    first.ensure_symbol_map_loaded(&module, &module, true);
    let first_map = first.image_states[&module]
        .symbol_map
        .get()
        .expect("first detached map")
        .clone();
    let mut second = make_symbolizer()?;
    second.ensure_symbol_map_loaded(&second_module, &second_module, true);
    let second_map = second.image_states[&second_module]
        .symbol_map
        .get()
        .expect("shared detached map");

    assert!(Rc::ptr_eq(&first_map, second_map));
    Ok(())
}

#[test]
fn shared_symbol_maps_do_not_alias_distinct_files_at_one_path() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("image");

    std::fs::write(&path, b"first").expect("write");
    let first = ImageKey::for_paths(&path, &path).expect("key for first file");
    std::fs::remove_file(&path).expect("remove");
    std::fs::write(&path, b"second-with-different-length").expect("rewrite");
    let second = ImageKey::for_paths(&path, &path).expect("key for second file");
    assert_ne!(
        first, second,
        "replacing the file at a path must not reuse the cached map"
    );
}

#[test]
fn module_address_index_handles_overlapping_ranges() -> crate::Result<()> {
    let outer = test_sym_module_with_range("/tmp/outer", 0x1000..0x5000);
    let mut inner = test_sym_module_with_range("/tmp/inner", 0x2000..0x3000);
    inner.is_executable = false;

    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.set_modules(vec![outer, inner]);

    assert_eq!(symbolizer.find_mapping(0x2500, false), Some(MappingId(1)));
    assert_eq!(symbolizer.find_mapping(0x2500, true), Some(MappingId(0)));
    assert_eq!(symbolizer.find_mapping(0x4000, false), Some(MappingId(0)));
    assert_eq!(symbolizer.find_mapping(0x5000, false), None);
    Ok(())
}

struct TestBackend;

impl SymbolizationBackend for TestBackend {
    const EXECUTABLE_ONLY: bool = true;
    const CACHE_MISSING_IMAGE_BASE: bool = false;

    fn resolve(_: &mut SymbolizerWrapper, image: &ResolvedImage) -> SymbolsRc {
        build_native_symbol(
            "resolved",
            SourceLocation::default(),
            &image.module_name,
            image.module_offset,
            false,
        )
        .into()
    }
}

struct PanicBackend;

impl SymbolizationBackend for PanicBackend {
    const EXECUTABLE_ONLY: bool = true;
    const CACHE_MISSING_IMAGE_BASE: bool = false;

    fn resolve(_: &mut SymbolizerWrapper, _: &ResolvedImage) -> SymbolsRc {
        panic!("cached address reached backend")
    }
}

#[test]
fn shared_batch_driver_caches_results_in_image_state() -> crate::Result<()> {
    let path = PathBuf::from("/tmp/libcached.so");
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.set_modules(vec![SymModule::new(
        path.clone(),
        0x1000..0x2000,
        Some((0x1000, 0)),
        true,
        false,
    )]);

    let mut results = Vec::new();
    symbolizer.symbolize_batch_with::<TestBackend>(&[0x1234, 0x1234], &mut results);

    assert_eq!(results.len(), 2);
    assert!(results[0].ptr_eq(&results[1]));
    assert_eq!(results[0][0].offset, 0x234);
    assert_eq!(
        results[0][0].offset_origin,
        Some(chronon_process::NativeOffsetOrigin::Module)
    );
    assert_eq!(symbolizer.image_states[&path].cached_addresses, [0x1234]);
    Ok(())
}

#[test]
fn resolved_symbol_cache_bypasses_mapping_and_backend() -> crate::Result<()> {
    let path = PathBuf::from("/tmp/libcached.so");
    let symbols = SymbolsRc::default();
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.cache_insert(0x1234, &path, symbols.clone());

    let mut results = Vec::new();
    symbolizer.symbolize_batch_with::<PanicBackend>(&[0x1234], &mut results);

    assert_eq!(results.len(), 1);
    assert!(results[0].ptr_eq(&symbols));

    symbolizer.set_include_inlines(false);
    assert!(symbolizer.resolved_symbols.single.is_empty());
    assert!(symbolizer.resolved_symbols.non_single.is_empty());
    assert!(symbolizer.image_states[&path].cached_addresses.is_empty());
    Ok(())
}

#[test]
fn resolved_symbol_cache_preserves_all_storage_forms() -> crate::Result<()> {
    let path = PathBuf::from("/tmp/libcached.so");
    let module = module_name_rc(&path);
    let make_symbol = |name: &str| {
        build_native_symbol(
            name.to_owned(),
            SourceLocation::default(),
            &module,
            0,
            false,
        )
    };
    let expected = [
        SymbolsRc::default(),
        vec![make_symbol("one")].into(),
        vec![make_symbol("outer"), make_symbol("inline")].into(),
    ];

    let mut symbolizer = SymbolizerWrapper::new(0)?;
    for (addr, symbols) in (1..).zip(&expected) {
        symbolizer.cache_insert(addr, &path, symbols.clone());
    }

    assert_eq!(symbolizer.resolved_symbols.single.len(), 1);
    assert_eq!(symbolizer.resolved_symbols.non_single.len(), 2);
    for (addr, symbols) in (1..).zip(&expected) {
        assert!(symbolizer
            .cached_symbols_by_address(addr)
            .unwrap()
            .ptr_eq(symbols));
    }

    symbolizer.invalidate_paths(std::iter::once(path.as_path()));
    assert!(symbolizer.resolved_symbols.single.is_empty());
    assert!(symbolizer.resolved_symbols.non_single.is_empty());
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn test_symbol_table_lookup() {
    let table = SymbolTable {
        symbols: vec![
            SymbolEntry {
                start: 0x1000,
                end: Some(0x1800),
                name: "func_a".to_string(),
            },
            SymbolEntry {
                start: 0x2000,
                end: Some(0x2800),
                name: "func_b".to_string(),
            },
            SymbolEntry {
                start: 0x3000,
                end: None,
                name: "func_c".to_string(),
            },
        ]
        .into_boxed_slice(),
    };

    // Exact match
    assert_eq!(table.lookup(0x1000), Some("func_a"));

    // Within func_a's range
    assert_eq!(table.lookup(0x1500), Some("func_a"));

    // Gap between func_a and func_b should not overreach.
    assert_eq!(table.lookup(0x1900), None);

    // Within func_b's range
    assert_eq!(table.lookup(0x2500), Some("func_b"));

    // Before first symbol
    assert_eq!(table.lookup(0x500), None);

    // After last symbol
    assert_eq!(table.lookup(0x4000), Some("func_c"));
}

#[cfg(target_os = "linux")]
#[test]
fn test_find_linux_debug_file_skips_mismatched_roots() {
    if !tool_available("cc") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let first_root = root.path().join("first-debug-root");
    let second_root = root.path().join("second-debug-root");
    let relative = Path::new(FIXTURE_BUILD_ID_DEBUG_PATH);
    let wrong_file = first_root.join(relative);
    let debug_file = second_root.join(relative);
    let (_, module) = compile_symbol_fixture(root.path(), &[FIXTURE_BUILD_ID_LINKER_ARG]);

    std::fs::create_dir_all(wrong_file.parent().unwrap()).unwrap();
    std::fs::write(&wrong_file, b"not the requested ELF").unwrap();
    std::fs::create_dir_all(debug_file.parent().unwrap()).unwrap();
    std::fs::copy(module, &debug_file).unwrap();

    let found = find_linux_debug_file_for_build_id(&FIXTURE_BUILD_ID, &[first_root, second_root]);
    assert_eq!(found, Some(debug_file));
}

#[cfg(target_os = "linux")]
fn run_tool(command: &mut std::process::Command) -> bool {
    command.status().is_ok_and(|status| status.success())
}

#[cfg(target_os = "linux")]
fn tool_available(program: &str) -> bool {
    static AVAILABLE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, bool>>,
    > = std::sync::OnceLock::new();
    let mut available = AVAILABLE
        .get_or_init(Default::default)
        .lock()
        .expect("tool cache lock");
    *available.entry(program.to_owned()).or_insert_with(|| {
        std::process::Command::new(program)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    })
}

#[cfg(target_os = "linux")]
fn tools_available(programs: &[&str]) -> bool {
    programs.iter().all(|program| tool_available(program))
}

#[cfg(target_os = "linux")]
fn llvm_gsymutil() -> Option<&'static str> {
    [
        "llvm-gsymutil",
        "llvm-gsymutil-22",
        "llvm-gsymutil-21",
        "llvm-gsymutil-20",
        "llvm-gsymutil-19",
        "llvm-gsymutil-18",
        "llvm-gsymutil-17",
        "llvm-gsymutil-16",
    ]
    .into_iter()
    .find(|program| tool_available(program))
}

#[cfg(target_os = "linux")]
fn fixture_function_addresses(path: &Path) -> (u64, u64) {
    let table = elf_function_table(path, ElfSymbolScope::All).expect("fixture symbol table");
    let mut internal = None;
    let mut exported = None;
    for (address, name) in table.entries() {
        match name {
            "internal_function" => internal = Some(address),
            "exported_function" => exported = Some(address),
            _ => {}
        }
    }
    (
        internal.expect("missing fixture function internal_function"),
        exported.expect("missing fixture function exported_function"),
    )
}

#[cfg(target_os = "linux")]
fn symbolize_two(
    symbolizer: &mut SymbolizerWrapper,
    addresses: [u64; 2],
) -> [Option<NativeSymbolRef>; 2] {
    let mut results = Vec::new();
    symbolizer.symbolize_batch_into(&addresses, &mut results);
    std::array::from_fn(|index| {
        results
            .get(index)
            .and_then(|symbols| symbols.first().cloned())
    })
}

#[cfg(target_os = "linux")]
fn symbolize_fixture(
    path: &Path,
    addresses: [u64; 2],
    mode: NativeSymbolizationMode,
    debug_dirs: &[PathBuf],
) -> [Option<NativeSymbolRef>; 2] {
    use wholesym::SymbolManagerConfig;

    let mut symbolizer = SymbolizerWrapper::new_with_config(0, mode).unwrap();
    symbolizer.local_debug_dirs = debug_dirs.to_vec().into_boxed_slice();
    symbolizer.symbol_manager = Some(SymbolManager::with_config(SymbolManagerConfig::new()));
    symbolizer.set_modules(vec![SymModule::new(
        path.to_path_buf(),
        0..u64::MAX,
        Some((0, 0)),
        true,
        false,
    )]);

    symbolize_two(&mut symbolizer, addresses)
}

#[cfg(target_os = "linux")]
fn symbolize_deleted_fixture(
    path: &Path,
    avma_range: Range<u64>,
    image_base: u64,
    addresses: [u64; 2],
    mode: NativeSymbolizationMode,
    debug_dirs: &[PathBuf],
    debuginfod_cache: Option<&Path>,
) -> [Option<NativeSymbolRef>; 2] {
    use wholesym::SymbolManagerConfig;

    let mut symbolizer = SymbolizerWrapper::new_with_config(std::process::id(), mode).unwrap();
    symbolizer.local_debug_dirs = debug_dirs.to_vec().into_boxed_slice();
    let mut config = debug_dirs
        .iter()
        .fold(SymbolManagerConfig::new(), |config, dir| {
            config.extra_symbol_directory(dir.clone())
        });
    if let Some(cache) = debuginfod_cache {
        config = config
            .use_debuginfod(true)
            .extra_debuginfod_server("http://127.0.0.1:9", cache);
    }
    symbolizer.symbol_manager = Some(SymbolManager::with_config(config));
    symbolizer.set_modules(vec![SymModule {
        path: path.to_path_buf(),
        avma_range,
        image_base: Some(ModuleImageBase::new(image_base, 0)),
        is_executable: true,
        backing: MappingBacking::Deleted,
        file_identity: None,
        captured_build_id: CapturedBuildId::Uncaptured,
        captured_memory_symbols: None,
        is_python_runtime: false,
    }]);

    symbolize_two(
        &mut symbolizer,
        addresses.map(|address| image_base + address),
    )
}

#[cfg(target_os = "linux")]
struct DeletedMapping {
    image_base: u64,
    avma_range: Range<u64>,
    handle: *mut libc::c_void,
}

#[cfg(target_os = "linux")]
impl DeletedMapping {
    /// `None` when the test binary is statically linked and cannot `dlopen`.
    fn new(module: &Path) -> Option<Self> {
        let module_c = std::ffi::CString::new(module.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: module_c is NUL-terminated and remains alive for the call.
        let handle = unsafe { libc::dlopen(module_c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            if !cfg!(target_env = "musl") {
                panic!("dlopen failed");
            }
            eprintln!("skipping: static binary cannot dlopen the fixture");
            return None;
        }
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let entries = chronon_process::proc_maps::proc_maps_entries(&maps).unwrap();
        let mapped: Vec<_> = entries
            .iter()
            .filter(|entry| entry.path() == Some(module))
            .collect();
        let image_base = mapped
            .iter()
            .find(|entry| entry.file_offset == 0)
            .map(|entry| entry.address_range.start as u64)
            .expect("zero-offset mapping");
        let avma_range = image_base
            ..mapped
                .iter()
                .map(|entry| entry.address_range.end as u64)
                .max()
                .expect("mapped image end");
        std::fs::remove_file(module).unwrap();
        Some(Self {
            image_base,
            avma_range,
            handle,
        })
    }
}

#[cfg(target_os = "linux")]
impl Drop for DeletedMapping {
    fn drop(&mut self) {
        // SAFETY: the fixture owns the non-null handle returned by dlopen.
        unsafe {
            libc::dlclose(self.handle);
        }
    }
}

#[cfg(target_os = "linux")]
fn write_symbol_fixture(path: &Path) {
    std::fs::write(
        path,
        br#"
            static __attribute__((noinline)) int internal_function(int value) {
                return value + 7;
            }
            __attribute__((visibility("default"), noinline))
            int exported_function(int value) { return internal_function(value); }
        "#,
    )
    .unwrap();
}

#[cfg(target_os = "linux")]
fn compile_symbol_fixture(root: &Path, extra_args: &[&str]) -> (PathBuf, PathBuf) {
    compile_symbol_fixture_with(root, "cc", extra_args)
}

#[cfg(target_os = "linux")]
fn compile_symbol_fixture_with(
    root: &Path,
    compiler: &str,
    extra_args: &[&str],
) -> (PathBuf, PathBuf) {
    let source = root.join("fixture.c");
    let module = root.join("libfixture.so");
    write_symbol_fixture(&source);
    let mut command = std::process::Command::new(compiler);
    command
        .arg("-shared")
        .arg("-fPIC")
        .args(extra_args)
        .arg("-o")
        .arg(&module)
        .arg(&source);
    assert!(run_tool(&mut command));
    (source, module)
}

#[cfg(target_os = "linux")]
fn build_split_dwarf_fixture(root: &Path, extra_args: &[&str]) -> (PathBuf, u64, u64, PathBuf) {
    build_split_dwarf_fixture_with(root, "cc", extra_args)
}

#[cfg(target_os = "linux")]
fn build_split_dwarf_fixture_with(
    root: &Path,
    compiler: &str,
    extra_args: &[&str],
) -> (PathBuf, u64, u64, PathBuf) {
    let fixture = compile_split_dwarf_fixture_with(root, compiler, extra_args);
    assert!(run_tool(
        std::process::Command::new("objcopy")
            .arg("--strip-symbol=internal_function")
            .arg(&fixture.0)
    ));
    fixture
}

#[cfg(target_os = "linux")]
fn compile_split_dwarf_fixture_with(
    root: &Path,
    compiler: &str,
    extra_args: &[&str],
) -> (PathBuf, u64, u64, PathBuf) {
    let args: Vec<_> = ["-O0", "-g", "-gsplit-dwarf"]
        .into_iter()
        .chain(extra_args.iter().copied())
        .collect();
    let (_, module) = compile_symbol_fixture_with(root, compiler, &args);
    let dwo = root
        .read_dir()
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "dwo"))
        .expect("split DWARF output");
    let (internal, exported) = fixture_function_addresses(&module);
    (module, internal, exported, dwo)
}

#[cfg(target_os = "linux")]
fn pack_split_dwarf(module: &Path, dwo: &Path) {
    let mut dwp = module.as_os_str().to_os_string();
    dwp.push(".dwp");
    assert!(run_tool(
        std::process::Command::new("llvm-dwp")
            .arg(dwo)
            .arg("-o")
            .arg(dwp)
    ));
    std::fs::remove_file(dwo).unwrap();
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FixtureSymbol {
    Missing,
    Fallback,
    FallbackSource,
    Name,
    Source,
}

#[cfg(target_os = "linux")]
const ALL_SYMBOLIZATION_MODES: [NativeSymbolizationMode; 3] = [
    NativeSymbolizationMode::Dynsym,
    NativeSymbolizationMode::Functions,
    NativeSymbolizationMode::Full,
];

#[cfg(target_os = "linux")]
const FIXTURE_BUILD_ID_LINKER_ARG: &str = "-Wl,--build-id=0x11223344556677889900aabbccddeeff";
#[cfg(target_os = "linux")]
const FIXTURE_BUILD_ID: [u8; 16] = [
    0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0x00, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
];
#[cfg(target_os = "linux")]
const FIXTURE_BUILD_ID_DEBUG_PATH: &str = ".build-id/11/223344556677889900aabbccddeeff.debug";
#[cfg(target_os = "linux")]
const NAMES_IN_ALL_MODES: [FixtureSymbol; 3] = [FixtureSymbol::Name; 3];
#[cfg(target_os = "linux")]
const INTERNAL_WITH_SOURCE: [FixtureSymbol; 3] = [
    FixtureSymbol::Missing,
    FixtureSymbol::Name,
    FixtureSymbol::Source,
];
#[cfg(target_os = "linux")]
const EXPORTED_WITH_SOURCE: [FixtureSymbol; 3] = [
    FixtureSymbol::Name,
    FixtureSymbol::Name,
    FixtureSymbol::Source,
];

#[cfg(target_os = "linux")]
fn assert_symbol_result(
    source: &str,
    symbol: Option<NativeSymbolRef>,
    expected_name: &str,
    mode: NativeSymbolizationMode,
    expected: FixtureSymbol,
) {
    match expected {
        FixtureSymbol::Missing => {
            if let Some(symbol) = symbol {
                panic!(
                    "{source} unexpectedly resolved {expected_name} as {} in {mode:?} mode",
                    symbol.name
                );
            }
        }
        FixtureSymbol::Fallback
        | FixtureSymbol::FallbackSource
        | FixtureSymbol::Name
        | FixtureSymbol::Source => {
            let symbol = symbol.unwrap_or_else(|| {
                panic!("{source} did not resolve {expected_name} in {mode:?} mode")
            });
            if matches!(
                expected,
                FixtureSymbol::Fallback | FixtureSymbol::FallbackSource
            ) {
                assert_ne!(symbol.name.as_ref(), expected_name, "{source} in {mode:?}");
            } else {
                assert_eq!(symbol.name.as_ref(), expected_name, "{source} in {mode:?}");
            }
            if matches!(
                expected,
                FixtureSymbol::Source | FixtureSymbol::FallbackSource
            ) {
                assert!(
                    symbol
                        .file()
                        .is_some_and(|file| file.ends_with("fixture.c")),
                    "{source} omitted source in {mode:?} mode"
                );
                assert!(
                    symbol.line().is_some(),
                    "{source} omitted source line in {mode:?} mode"
                );
            } else {
                assert_eq!(symbol.file(), None, "{source} read DWARF in {mode:?} mode");
                assert_eq!(symbol.line(), None, "{source} read DWARF in {mode:?} mode");
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn assert_symbolization_matrix_with(
    source: &str,
    internal: u64,
    exported: u64,
    internal_expected: [FixtureSymbol; 3],
    exported_expected: [FixtureSymbol; 3],
    mut symbolize: impl FnMut(NativeSymbolizationMode, [u64; 2]) -> [Option<NativeSymbolRef>; 2],
) {
    for ((mode, internal_expected), exported_expected) in ALL_SYMBOLIZATION_MODES
        .into_iter()
        .zip(internal_expected)
        .zip(exported_expected)
    {
        let [internal_symbol, exported_symbol] = symbolize(mode, [internal, exported]);
        assert_symbol_result(
            source,
            internal_symbol,
            "internal_function",
            mode,
            internal_expected,
        );
        assert_symbol_result(
            source,
            exported_symbol,
            "exported_function",
            mode,
            exported_expected,
        );
    }
}

#[cfg(target_os = "linux")]
struct DeletedMatrixCase<'a> {
    source: &'a str,
    module: &'a Path,
    mapping: &'a DeletedMapping,
    debug_dirs: &'a [PathBuf],
    debuginfod_cache: Option<&'a Path>,
    internal: u64,
    exported: u64,
    internal_expected: [FixtureSymbol; 3],
}

#[cfg(target_os = "linux")]
fn assert_deleted_symbolization_matrix(case: DeletedMatrixCase<'_>) {
    assert_symbolization_matrix_with(
        case.source,
        case.internal,
        case.exported,
        case.internal_expected,
        EXPORTED_WITH_SOURCE,
        |mode, addresses| {
            symbolize_deleted_fixture(
                case.module,
                case.mapping.avma_range.clone(),
                case.mapping.image_base,
                addresses,
                mode,
                case.debug_dirs,
                case.debuginfod_cache,
            )
        },
    );
}

#[cfg(target_os = "linux")]
fn assert_symbolization_matrix(
    source: &str,
    module: &Path,
    debug_dirs: &[PathBuf],
    internal: u64,
    exported: u64,
    internal_expected: [FixtureSymbol; 3],
    exported_expected: [FixtureSymbol; 3],
) {
    assert_symbolization_matrix_with(
        source,
        internal,
        exported,
        internal_expected,
        exported_expected,
        |mode, addresses| symbolize_fixture(module, addresses, mode, debug_dirs),
    );
}

#[cfg(target_os = "linux")]
fn add_detached_debug_file(module: &Path, detached: &Path) {
    assert!(run_tool(
        std::process::Command::new("objcopy")
            .arg("--only-keep-debug")
            .arg(module)
            .arg(detached)
    ));
    assert!(run_tool(
        std::process::Command::new("strip")
            .arg("--strip-unneeded")
            .arg(module)
    ));
}

#[cfg(target_os = "linux")]
fn add_gnu_debuglink(module: &Path, detached: &Path) {
    assert!(run_tool(
        std::process::Command::new("objcopy")
            .arg(format!("--add-gnu-debuglink={}", detached.display()))
            .arg(module)
    ));
}

#[cfg(target_os = "linux")]
fn gsym_fixture_bytes(build_id: &[u8], address: u64, name: &str) -> Vec<u8> {
    use gsym::{AddressRange, FileEntry, Function, GsymBuilder, LineEntry};

    let mut builder = GsymBuilder::new().build_id(build_id);
    let source = builder
        .add_file(FileEntry::new(b"/gsym/source", b"preferred.c"))
        .unwrap();
    builder
        .add_function(Function {
            lines: vec![LineEntry::new(address, source, 42)],
            ..Function::new(AddressRange::new(address, address.saturating_add(2)), name)
        })
        .unwrap();
    builder.to_bytes().unwrap()
}

#[cfg(target_os = "linux")]
fn write_gsym_fixture(output: &Path, build_id: &[u8], address: u64, name: &str) {
    std::fs::create_dir_all(output.parent().expect("GSYM parent")).unwrap();
    std::fs::write(output, gsym_fixture_bytes(build_id, address, name)).unwrap();
}

#[cfg(target_os = "linux")]
fn adjacent_gsym_path(module: &Path) -> PathBuf {
    linux_gsym::gsym_candidate_paths(module, None, &[])
        .into_iter()
        .next()
        .expect("adjacent candidate")
}

#[cfg(target_os = "linux")]
fn install_build_id_debug(root: &Path, source: &Path) -> PathBuf {
    let debug_file = root.join(FIXTURE_BUILD_ID_DEBUG_PATH);
    std::fs::create_dir_all(debug_file.parent().unwrap()).unwrap();
    std::fs::copy(source, &debug_file).unwrap();
    debug_file
}

#[cfg(target_os = "linux")]
#[test]
fn full_symbolization_prefers_adjacent_gsym() {
    use wholesym::SymbolManagerConfig;

    if !tool_available("cc") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (source, module) =
        compile_symbol_fixture(root.path(), &["-O0", "-g", FIXTURE_BUILD_ID_LINKER_ARG]);
    let (internal, exported) = fixture_function_addresses(&module);
    write_gsym_fixture(
        &adjacent_gsym_path(&module),
        &FIXTURE_BUILD_ID,
        internal,
        "gsym_preferred",
    );

    let mut symbolizer =
        SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Full).expect("symbolizer");
    symbolizer.local_debug_dirs = Box::default();
    symbolizer.symbol_manager = Some(SymbolManager::with_config(SymbolManagerConfig::new()));
    symbolizer.set_modules(vec![SymModule::new(
        module.clone(),
        0..u64::MAX,
        Some((0, 0)),
        true,
        false,
    )]);
    let [symbol, adjacent_symbol] =
        symbolize_two(&mut symbolizer, [internal, internal.saturating_add(1)]);
    let symbol = symbol.expect("GSYM symbol");
    let adjacent_symbol = adjacent_symbol.expect("adjacent GSYM symbol");
    assert_eq!(symbol.name.as_ref(), "gsym_preferred");
    assert_eq!(symbol.file(), Some("/gsym/source/preferred.c"));
    assert_eq!(symbol.line(), Some(42));
    assert!(Rc::ptr_eq(&symbol.name, &adjacent_symbol.name));
    assert!(Rc::ptr_eq(
        symbol.file_rc().expect("source path"),
        adjacent_symbol.file_rc().expect("adjacent source path")
    ));
    let [fallback, _] = symbolize_two(&mut symbolizer, [exported, u64::MAX]);
    let fallback = fallback.expect("DWARF fallback");
    assert_eq!(fallback.name.as_ref(), "exported_function");
    assert_eq!(fallback.file(), source.to_str());
    assert_eq!(fallback.line(), Some(6));
    let state = &symbolizer.image_states[&module];
    assert!(state.gsym_map.get().is_some());
    assert!(state.symbol_map.is_attempted());
}

#[cfg(target_os = "linux")]
#[test]
fn live_symbolizer_adopts_a_published_cache_entry() {
    check_published_cache_entry(0);
}

#[cfg(target_os = "linux")]
#[test]
fn exhausted_symbol_generation_retains_cached_symbols() {
    check_published_cache_entry(u64::MAX);
}

#[cfg(target_os = "linux")]
fn check_published_cache_entry(initial_generation: u64) {
    use gsym_cache::{BuildId, Cache, PopulationOutcome};
    use std::io::Write;
    use std::num::NonZeroUsize;
    use wholesym::SymbolManagerConfig;

    if !tool_available("cc") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) =
        compile_symbol_fixture(root.path(), &["-O0", "-g", FIXTURE_BUILD_ID_LINKER_ARG]);
    let (internal, _) = fixture_function_addresses(&module);
    let cache = Cache::open(root.path().join("cache"), 1_u32.into()).unwrap();
    let (session, queue) =
        GsymCacheSession::new(cache, NonZeroUsize::new(2).expect("nonzero capacity"));

    let mut symbolizer =
        SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Full).unwrap();
    symbolizer.local_debug_dirs = Box::default();
    symbolizer.symbol_manager = Some(SymbolManager::with_config(SymbolManagerConfig::new()));
    symbolizer.set_gsym_cache_session(session);
    symbolizer.set_modules(vec![SymModule::new(
        module.clone(),
        0..u64::MAX,
        Some((0, 0)),
        true,
        false,
    )]);

    let [before, _] = symbolize_two(&mut symbolizer, [internal, u64::MAX]);
    assert_eq!(
        before.expect("DWARF fallback").name.as_ref(),
        "internal_function"
    );
    let GsymCacheRequest::Build(request) = queue.recv().expect("cache build request") else {
        panic!("expected build request");
    };
    let build_id = BuildId::new(FIXTURE_BUILD_ID).unwrap();
    assert_eq!(request.build_id(), &build_id);
    assert_eq!(request.image(), module);

    let PopulationOutcome::Acquired(population) =
        queue.cache().try_begin_population(&build_id).unwrap()
    else {
        panic!("expected population ownership");
    };
    let mut writer = population.into_writer().unwrap();
    writer
        .write_all(&gsym_fixture_bytes(
            &FIXTURE_BUILD_ID,
            internal,
            "cached_preferred",
        ))
        .unwrap();
    drop(writer.publish().unwrap().into_entry());
    queue.finish(request, GsymBuildOutcome::Published);

    symbolizer.symbol_generation = initial_generation;
    let generation = symbolizer.refresh_symbols();
    assert!(generation > 0);
    assert_eq!(symbolizer.refresh_symbols(), generation);
    let [after, _] = symbolize_two(&mut symbolizer, [internal, u64::MAX]);
    assert_eq!(symbolizer.refresh_symbols(), generation);
    let after = after.expect("published GSYM symbol");
    if initial_generation == u64::MAX {
        assert_eq!(generation, u64::MAX);
        assert_eq!(after.name.as_ref(), "internal_function");
        assert!(symbolizer.image_states[&module].gsym_map.is_failed());
        return;
    }
    assert_eq!(after.name.as_ref(), "cached_preferred");
    assert_eq!(after.file(), Some("/gsym/source/preferred.c"));
    assert_eq!(after.line(), Some(42));
}

#[cfg(target_os = "linux")]
#[test]
fn replaced_linked_image_does_not_queue_gsym_build() {
    use gsym_cache::Cache;
    use std::num::NonZeroUsize;
    use std::os::unix::fs::MetadataExt;

    let root = tempfile::tempdir().unwrap();
    let image_path = root.path().join("image.so");
    let replacement_path = root.path().join("replacement.so");
    std::fs::write(&image_path, b"original image").unwrap();
    let original = std::fs::metadata(&image_path).unwrap();
    std::fs::write(&replacement_path, b"replacement image").unwrap();
    std::fs::rename(replacement_path, &image_path).unwrap();

    let cache = Cache::open(root.path().join("cache"), 1_u32.into()).unwrap();
    let (session, queue) = GsymCacheSession::new(cache, NonZeroUsize::new(2).unwrap());
    let mut symbolizer =
        SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Full).unwrap();
    symbolizer.local_debug_dirs = Box::default();
    symbolizer.set_gsym_cache_session(session);
    let mut image = linked_resolved_image(&image_path, ModuleImageBase::new(0, 0));
    image.file_identity = Some(stackpulse_jit::FileIdentity {
        device: original.dev(),
        inode: original.ino(),
    });
    image.captured_build_id = CapturedBuildId::Present {
        bytes: Arc::from([0x12, 0x34]),
        little_endian: true,
    };

    assert!(!symbolizer.ensure_gsym_map_loaded(&image));
    symbolizer.gsym_client.request_pending_builds();
    drop(symbolizer);
    assert!(
        queue.recv().is_err(),
        "replacement path was queued for GSYM conversion"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn full_symbolization_reads_llvm_gsym() {
    let Some(gsymutil) = llvm_gsymutil() else {
        return;
    };
    if !tool_available("cc") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (source, module) =
        compile_symbol_fixture(root.path(), &["-O0", "-g", FIXTURE_BUILD_ID_LINKER_ARG]);
    let (internal, exported) = fixture_function_addresses(&module);
    assert!(run_tool(
        std::process::Command::new(gsymutil)
            .arg(format!("--convert={}", module.display()))
            .arg(format!(
                "--out-file={}",
                adjacent_gsym_path(&module).display()
            ))
            .arg("--num-threads=1")
            .arg("--quiet")
    ));

    let [symbol, _] = symbolize_fixture(
        &module,
        [internal, exported],
        NativeSymbolizationMode::Full,
        &[],
    );
    let symbol = symbol.expect("LLVM GSYM symbol");
    assert_eq!(symbol.name.as_ref(), "internal_function");
    assert_eq!(symbol.file(), source.to_str());
    assert!(symbol.line().is_some());
}

#[cfg(target_os = "linux")]
#[test]
fn full_symbolization_finds_gsym_in_build_id_debug_tree() {
    if !tool_available("cc") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) =
        compile_symbol_fixture(root.path(), &["-O0", "-g", FIXTURE_BUILD_ID_LINKER_ARG]);
    let (internal, _) = fixture_function_addresses(&module);
    write_gsym_fixture(
        &adjacent_gsym_path(&module),
        b"a different build",
        internal,
        "wrong_adjacent_gsym",
    );
    let debug_root = root.path().join("debug-root");
    let output = debug_root
        .join(FIXTURE_BUILD_ID_DEBUG_PATH)
        .with_extension("gsym");
    write_gsym_fixture(&output, &FIXTURE_BUILD_ID, internal, "build_id_gsym");

    let [symbol, _] = symbolize_fixture(
        &module,
        [internal, internal.saturating_add(1)],
        NativeSymbolizationMode::Full,
        &[debug_root],
    );
    assert_eq!(
        symbol.expect("build-ID GSYM symbol").name.as_ref(),
        "build_id_gsym"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn mismatched_gsym_build_id_falls_back_to_elf_debug_info() {
    if !tool_available("cc") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) =
        compile_symbol_fixture(root.path(), &["-O0", "-g", FIXTURE_BUILD_ID_LINKER_ARG]);
    let (internal, exported) = fixture_function_addresses(&module);
    write_gsym_fixture(
        &adjacent_gsym_path(&module),
        b"a different build",
        internal,
        "wrong_gsym",
    );

    let [symbol, _] = symbolize_fixture(
        &module,
        [internal, exported],
        NativeSymbolizationMode::Full,
        &[],
    );
    assert_eq!(
        symbol.expect("ELF/DWARF fallback").name.as_ref(),
        "internal_function"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn shared_symbol_maps_reuse_one_gsym_mapping() -> crate::Result<()> {
    if !tool_available("cc") {
        return Ok(());
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) =
        compile_symbol_fixture(root.path(), &["-O0", "-g", FIXTURE_BUILD_ID_LINKER_ARG]);
    let (internal, _) = fixture_function_addresses(&module);
    write_gsym_fixture(
        &adjacent_gsym_path(&module),
        &FIXTURE_BUILD_ID,
        internal,
        "shared_gsym",
    );
    let shared = SharedSymbolMaps::new();
    let image = linked_resolved_image(&module, ModuleImageBase::new(0, 0));

    let mut first = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
    assert!(first.ensure_gsym_map_loaded(&image));
    let first_map = first.image_states[&module]
        .gsym_map
        .get()
        .expect("first GSYM map")
        .clone();

    let mut second = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
    assert!(second.ensure_gsym_map_loaded(&image));
    let second_map = second.image_states[&module]
        .gsym_map
        .get()
        .expect("second GSYM map");

    assert!(Rc::ptr_eq(&first_map, second_map));
    assert_eq!(shared.live_map_count(), 1);

    let mapping = SymModule::new(module.clone(), 0..u64::MAX, Some((0, 0)), true, false);
    first.set_modules(vec![mapping.clone()]);
    second.set_modules(vec![mapping]);
    let [first_symbol, _] = symbolize_two(&mut first, [internal, internal.saturating_add(1)]);
    let [second_symbol, _] = symbolize_two(&mut second, [internal, internal.saturating_add(1)]);
    let first_symbol = first_symbol.expect("first GSYM symbol");
    let second_symbol = second_symbol.expect("second GSYM symbol");
    assert!(Rc::ptr_eq(&first_symbol.name, &second_symbol.name));
    assert!(Rc::ptr_eq(
        first_symbol.file_rc().expect("first source path"),
        second_symbol.file_rc().expect("second source path")
    ));

    first_map.invalidate();
    assert!(!second.ensure_gsym_map_loaded(&image));
    assert!(second.image_states[&module].gsym_map.get().is_none());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_embedded_symtab_without_dwarf() {
    if !tool_available("cc") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) = compile_symbol_fixture(root.path(), &[]);
    let (internal, exported) = fixture_function_addresses(&module);

    assert_symbolization_matrix(
        "embedded symtab",
        &module,
        &[],
        internal,
        exported,
        [
            FixtureSymbol::Missing,
            FixtureSymbol::Name,
            FixtureSymbol::Name,
        ],
        NAMES_IN_ALL_MODES,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_embedded_dwarf() {
    if !tool_available("cc") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) = compile_symbol_fixture(root.path(), &["-O0", "-g"]);
    let (internal, exported) = fixture_function_addresses(&module);

    assert_symbolization_matrix(
        "embedded dwarf",
        &module,
        &[],
        internal,
        exported,
        INTERNAL_WITH_SOURCE,
        EXPORTED_WITH_SOURCE,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_dynsym_only() {
    if !tools_available(&["cc", "strip"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) = compile_symbol_fixture(root.path(), &[]);
    let (internal, exported) = fixture_function_addresses(&module);
    assert!(run_tool(
        std::process::Command::new("strip")
            .arg("--strip-all")
            .arg(&module)
    ));

    assert_symbolization_matrix(
        "dynsym only",
        &module,
        &[],
        internal,
        exported,
        [
            FixtureSymbol::Missing,
            FixtureSymbol::Missing,
            FixtureSymbol::Fallback,
        ],
        NAMES_IN_ALL_MODES,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_build_id_debug_file() {
    if !tools_available(&["cc", "objcopy", "strip"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) =
        compile_symbol_fixture(root.path(), &["-O0", "-g", FIXTURE_BUILD_ID_LINKER_ARG]);
    let (internal, exported) = fixture_function_addresses(&module);
    let detached = root.path().join("libfixture.so.debug");
    add_detached_debug_file(&module, &detached);
    install_build_id_debug(root.path(), &detached);

    assert_symbolization_matrix(
        "build-id debug file",
        &module,
        &[root.path().to_path_buf()],
        internal,
        exported,
        INTERNAL_WITH_SOURCE,
        EXPORTED_WITH_SOURCE,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_build_id_symbol_table_without_dwarf() {
    if !tools_available(&["cc", "objcopy", "strip"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) = compile_symbol_fixture(root.path(), &[FIXTURE_BUILD_ID_LINKER_ARG]);
    let (internal, exported) = fixture_function_addresses(&module);
    let detached = root.path().join("libfixture.so.debug");
    add_detached_debug_file(&module, &detached);
    install_build_id_debug(root.path(), &detached);

    assert_symbolization_matrix(
        "build-id symbol table without DWARF",
        &module,
        &[root.path().to_path_buf()],
        internal,
        exported,
        [
            FixtureSymbol::Missing,
            FixtureSymbol::Name,
            FixtureSymbol::Name,
        ],
        NAMES_IN_ALL_MODES,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_merges_build_id_and_debuglink_tables() {
    if !tools_available(&["cc", "objcopy", "strip"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) =
        compile_symbol_fixture(root.path(), &["-O0", "-g", FIXTURE_BUILD_ID_LINKER_ARG]);
    let (internal, exported) = fixture_function_addresses(&module);
    let debuglink_file = root.path().join("libfixture.so.debug");
    assert!(run_tool(
        std::process::Command::new("objcopy")
            .arg("--only-keep-debug")
            .arg(&module)
            .arg(&debuglink_file)
    ));
    let build_id_file = install_build_id_debug(root.path(), &debuglink_file);
    assert!(run_tool(
        std::process::Command::new("objcopy")
            .arg("--strip-symbol=internal_function")
            .arg(&build_id_file)
    ));
    assert!(run_tool(
        std::process::Command::new("strip")
            .arg("--strip-unneeded")
            .arg(&module)
    ));
    add_gnu_debuglink(&module, &debuglink_file);

    assert_symbolization_matrix(
        "merged build-id and debuglink symbol tables",
        &module,
        &[root.path().to_path_buf()],
        internal,
        exported,
        INTERNAL_WITH_SOURCE,
        EXPORTED_WITH_SOURCE,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_debuglink_subdirectory() {
    if !tools_available(&["cc", "objcopy", "strip"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) = compile_symbol_fixture(root.path(), &["-O0", "-g"]);
    let (internal, exported) = fixture_function_addresses(&module);
    let debug_dir = root.path().join(".debug");
    std::fs::create_dir(&debug_dir).unwrap();
    let detached = debug_dir.join("libfixture.so.debug");
    add_detached_debug_file(&module, &detached);
    add_gnu_debuglink(&module, &detached);

    assert_symbolization_matrix(
        "debuglink .debug subdirectory",
        &module,
        &[],
        internal,
        exported,
        INTERNAL_WITH_SOURCE,
        EXPORTED_WITH_SOURCE,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_debuglink_without_build_id_note() {
    if !tools_available(&["cc", "objcopy", "strip"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) = compile_symbol_fixture(root.path(), &["-O0", "-g", "-Wl,--build-id"]);
    let (internal, exported) = fixture_function_addresses(&module);
    let detached = root.path().join("libfixture.so.debug");
    add_detached_debug_file(&module, &detached);
    assert!(run_tool(
        std::process::Command::new("objcopy")
            .arg("--remove-section=.note.gnu.build-id")
            .arg(&detached)
    ));
    add_gnu_debuglink(&module, &detached);

    assert_symbolization_matrix(
        "debuglink without build-id note",
        &module,
        &[],
        internal,
        exported,
        INTERNAL_WITH_SOURCE,
        EXPORTED_WITH_SOURCE,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_compressed_debuglink_file() {
    if !tools_available(&["cc", "objcopy", "strip"]) {
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("base");
    std::fs::create_dir(&base).unwrap();
    let (_, base_module) = compile_symbol_fixture(&base, &["-O0", "-g"]);
    let (internal, exported) = fixture_function_addresses(&base_module);
    let base_detached = base.join("libfixture.so.debug");
    add_detached_debug_file(&base_module, &base_detached);

    for compression in ["zlib", "zlib-gnu", "zlib-gabi", "zstd"] {
        let case = root.path().join(compression);
        std::fs::create_dir(&case).unwrap();
        let module = case.join("libfixture.so");
        let detached = case.join("libfixture.so.debug");
        std::fs::copy(&base_module, &module).unwrap();
        std::fs::copy(&base_detached, &detached).unwrap();
        assert!(run_tool(
            std::process::Command::new("objcopy")
                .arg(format!("--compress-debug-sections={compression}"))
                .arg(&detached)
        ));
        add_gnu_debuglink(&module, &detached);

        assert_symbolization_matrix(
            compression,
            &module,
            &[],
            internal,
            exported,
            INTERNAL_WITH_SOURCE,
            EXPORTED_WITH_SOURCE,
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_missing_and_corrupt_debuglink() {
    if !tools_available(&["cc", "objcopy", "strip"]) {
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("base");
    std::fs::create_dir(&base).unwrap();
    let (_, base_module) = compile_symbol_fixture(&base, &["-O0", "-g"]);
    let (internal, exported) = fixture_function_addresses(&base_module);
    let base_detached = base.join("libfixture.so.debug");
    add_detached_debug_file(&base_module, &base_detached);

    for missing in [false, true] {
        let case = root
            .path()
            .join(if missing { "missing" } else { "corrupt" });
        std::fs::create_dir(&case).unwrap();
        let module = case.join("libfixture.so");
        let detached = case.join("libfixture.so.debug");
        std::fs::copy(&base_module, &module).unwrap();
        std::fs::copy(&base_detached, &detached).unwrap();
        add_gnu_debuglink(&module, &detached);
        if missing {
            std::fs::remove_file(detached).unwrap();
        } else {
            std::fs::write(detached, b"corrupt debug file").unwrap();
        }

        assert_symbolization_matrix(
            if missing {
                "missing debuglink"
            } else {
                "corrupt debuglink"
            },
            &module,
            &[],
            internal,
            exported,
            [
                FixtureSymbol::Missing,
                FixtureSymbol::Missing,
                FixtureSymbol::Fallback,
            ],
            NAMES_IN_ALL_MODES,
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_split_dwo() {
    if !tools_available(&["cc", "objcopy"]) {
        return;
    }
    for dwarf_version in ["-gdwarf-4", "-gdwarf-5"] {
        let root = tempfile::tempdir().unwrap();
        let (module, internal, exported, _dwo) =
            build_split_dwarf_fixture(root.path(), &[dwarf_version]);

        assert_symbolization_matrix(
            dwarf_version,
            &module,
            &[],
            internal,
            exported,
            [
                FixtureSymbol::Missing,
                FixtureSymbol::Fallback,
                FixtureSymbol::Source,
            ],
            EXPORTED_WITH_SOURCE,
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_detached_debug_with_split_dwo() {
    if !tools_available(&["cc", "objcopy", "strip"]) {
        return;
    }
    for dwarf_version in ["-gdwarf-4", "-gdwarf-5"] {
        let root = tempfile::tempdir().unwrap();
        let (module, internal, exported, _dwo) =
            compile_split_dwarf_fixture_with(root.path(), "cc", &[dwarf_version]);
        let detached = root.path().join("libfixture.so.debug");
        add_detached_debug_file(&module, &detached);
        add_gnu_debuglink(&module, &detached);

        assert_symbolization_matrix(
            dwarf_version,
            &module,
            &[],
            internal,
            exported,
            INTERNAL_WITH_SOURCE,
            EXPORTED_WITH_SOURCE,
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_split_dwp_without_dwo() {
    if !tools_available(&["cc", "objcopy", "llvm-dwp"]) {
        return;
    }
    let mut fixtures = vec![(
        "cc DWARF 4 input + llvm-dwp",
        "cc",
        "-gdwarf-4",
        FixtureSymbol::Fallback,
    )];
    if tool_available("clang") {
        fixtures.push((
            "Clang DWARF 5 input + llvm-dwp",
            "clang",
            "-gdwarf-5",
            FixtureSymbol::Missing,
        ));
    }
    for (source, compiler, dwarf_version, functions_expected) in fixtures {
        let root = tempfile::tempdir().unwrap();
        let (module, internal, exported, dwo) =
            build_split_dwarf_fixture_with(root.path(), compiler, &[dwarf_version]);
        pack_split_dwarf(&module, &dwo);

        assert_symbolization_matrix(
            source,
            &module,
            &[],
            internal,
            exported,
            [
                FixtureSymbol::Missing,
                functions_expected,
                FixtureSymbol::Source,
            ],
            EXPORTED_WITH_SOURCE,
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_detached_debug_with_split_dwp() {
    if !tools_available(&["cc", "objcopy", "strip", "llvm-dwp"]) {
        return;
    }
    let mut fixtures = vec![("detached cc DWARF 4 input + llvm-dwp", "cc", "-gdwarf-4")];
    if tool_available("clang") {
        fixtures.push((
            "detached Clang DWARF 5 input + llvm-dwp",
            "clang",
            "-gdwarf-5",
        ));
    }
    for (source, compiler, dwarf_version) in fixtures {
        let root = tempfile::tempdir().unwrap();
        let (module, internal, exported, dwo) =
            compile_split_dwarf_fixture_with(root.path(), compiler, &[dwarf_version]);
        pack_split_dwarf(&module, &dwo);
        let detached = root.path().join("libfixture.so.debug");
        add_detached_debug_file(&module, &detached);
        add_gnu_debuglink(&module, &detached);

        assert_symbolization_matrix(
            source,
            &module,
            &[],
            internal,
            exported,
            INTERNAL_WITH_SOURCE,
            EXPORTED_WITH_SOURCE,
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_missing_split_dwarf_files() {
    if !tools_available(&["cc", "objcopy"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (module, internal, exported, dwo) = build_split_dwarf_fixture(root.path(), &[]);
    std::fs::remove_file(dwo).unwrap();

    assert_symbolization_matrix(
        "missing dwo and dwp",
        &module,
        &[],
        internal,
        exported,
        [
            FixtureSymbol::Missing,
            FixtureSymbol::Fallback,
            FixtureSymbol::FallbackSource,
        ],
        EXPORTED_WITH_SOURCE,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_mismatched_build_id_debug_file() {
    if !tools_available(&["cc", "strip"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) =
        compile_symbol_fixture(root.path(), &["-O0", "-g", FIXTURE_BUILD_ID_LINKER_ARG]);
    let (internal, exported) = fixture_function_addresses(&module);
    let wrong_root = root.path().join("wrong");
    std::fs::create_dir(&wrong_root).unwrap();
    let (_, wrong_debug) = compile_symbol_fixture(
        &wrong_root,
        &[
            "-O0",
            "-g",
            "-Wl,--build-id=0xffeeddccbbaa00998877665544332211",
        ],
    );
    install_build_id_debug(root.path(), &wrong_debug);
    assert!(run_tool(
        std::process::Command::new("strip")
            .arg("--strip-unneeded")
            .arg(&module)
    ));

    assert_symbolization_matrix(
        "mismatched build-id debug file",
        &module,
        &[root.path().to_path_buf()],
        internal,
        exported,
        [
            FixtureSymbol::Missing,
            FixtureSymbol::Missing,
            FixtureSymbol::Fallback,
        ],
        NAMES_IN_ALL_MODES,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_compressed_embedded_dwarf() {
    if !tools_available(&["cc", "objcopy"]) {
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("base");
    std::fs::create_dir(&base).unwrap();
    let (_, base_module) = compile_symbol_fixture(&base, &["-O0", "-g"]);
    let (internal, exported) = fixture_function_addresses(&base_module);

    for compression in ["zlib", "zlib-gnu", "zlib-gabi", "zstd"] {
        let module = root.path().join(format!("libfixture-{compression}.so"));
        std::fs::copy(&base_module, &module).unwrap();
        assert!(run_tool(
            std::process::Command::new("objcopy")
                .arg(format!("--compress-debug-sections={compression}"))
                .arg(&module)
        ));

        assert_symbolization_matrix(
            compression,
            &module,
            &[],
            internal,
            exported,
            INTERNAL_WITH_SOURCE,
            EXPORTED_WITH_SOURCE,
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_gnu_debugdata() {
    if !tools_available(&["cc", "objcopy", "strip", "xz"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) = compile_symbol_fixture(root.path(), &["-O0", "-g"]);
    let (internal, exported) = fixture_function_addresses(&module);
    let mini = root.path().join("mini.elf");
    std::fs::copy(&module, &mini).unwrap();
    let compressed = std::process::Command::new("xz")
        .arg("--compress")
        .arg("--stdout")
        .arg(&mini)
        .output()
        .unwrap();
    assert!(compressed.status.success());
    let mini_xz = root.path().join("mini.elf.xz");
    std::fs::write(&mini_xz, compressed.stdout).unwrap();
    assert!(run_tool(
        std::process::Command::new("strip")
            .arg("--strip-all")
            .arg(&module)
    ));
    assert!(run_tool(
        std::process::Command::new("objcopy")
            .arg(format!(
                "--add-section=.gnu_debugdata={}",
                mini_xz.display()
            ))
            .arg(&module)
    ));

    assert_symbolization_matrix(
        "gnu_debugdata",
        &module,
        &[],
        internal,
        exported,
        [
            FixtureSymbol::Missing,
            FixtureSymbol::Missing,
            FixtureSymbol::Source,
        ],
        EXPORTED_WITH_SOURCE,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_debugaltlink_dwz() {
    if !tools_available(&["cc", "dwz"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let first_root = root.path().join("first");
    let second_root = root.path().join("second");
    std::fs::create_dir(&first_root).unwrap();
    std::fs::create_dir(&second_root).unwrap();
    let (_, module) = compile_symbol_fixture(&first_root, &["-O0", "-g", "-Wl,--build-id"]);
    let (_, second) = compile_symbol_fixture(&second_root, &["-O0", "-g", "-Wl,--build-id"]);
    let (internal, exported) = fixture_function_addresses(&module);
    let supplementary = first_root.join("common.debug");
    assert!(run_tool(
        std::process::Command::new("dwz")
            .arg("-m")
            .arg(&supplementary)
            .arg(&module)
            .arg(&second)
    ));

    assert_symbolization_matrix(
        "debugaltlink dwz",
        &module,
        &[],
        internal,
        exported,
        INTERNAL_WITH_SOURCE,
        EXPORTED_WITH_SOURCE,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_deleted_mapping_with_build_id_debug() {
    if !tools_available(&["cc", "objcopy", "strip"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) =
        compile_symbol_fixture(root.path(), &["-O0", "-g", FIXTURE_BUILD_ID_LINKER_ARG]);
    let (internal, exported) = fixture_function_addresses(&module);
    let detached = root.path().join("libfixture.so.debug");
    add_detached_debug_file(&module, &detached);
    install_build_id_debug(root.path(), &detached);
    let Some(mapping) = DeletedMapping::new(&module) else {
        return;
    };

    assert_deleted_symbolization_matrix(DeletedMatrixCase {
        source: "deleted mapping with build-id debug file",
        module: &module,
        mapping: &mapping,
        debug_dirs: &[root.path().into()],
        debuginfod_cache: None,
        internal,
        exported,
        internal_expected: INTERNAL_WITH_SOURCE,
    });
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_deleted_mapping_with_64k_page_alignment() {
    if !tools_available(&["cc", "objcopy", "strip"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) = compile_symbol_fixture(
        root.path(),
        &[
            "-O0",
            "-g",
            FIXTURE_BUILD_ID_LINKER_ARG,
            "-Wl,-z,max-page-size=65536",
        ],
    );
    let (internal, exported) = fixture_function_addresses(&module);
    let detached = root.path().join("libfixture.so.debug");
    add_detached_debug_file(&module, &detached);
    install_build_id_debug(root.path(), &detached);
    let Some(mapping) = DeletedMapping::new(&module) else {
        return;
    };

    assert_deleted_symbolization_matrix(DeletedMatrixCase {
        source: "deleted mapping with 64KiB page alignment",
        module: &module,
        mapping: &mapping,
        debug_dirs: &[root.path().into()],
        debuginfod_cache: None,
        internal,
        exported,
        internal_expected: INTERNAL_WITH_SOURCE,
    });
}

#[cfg(target_os = "linux")]
#[test]
fn symbolization_matrix_deleted_mapping_with_debuginfod_cache() {
    if !tools_available(&["cc", "objcopy", "strip"]) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (_, module) =
        compile_symbol_fixture(root.path(), &["-O0", "-g", FIXTURE_BUILD_ID_LINKER_ARG]);
    let (internal, exported) = fixture_function_addresses(&module);
    let detached = root.path().join("libfixture.so.debug");
    add_detached_debug_file(&module, &detached);
    let cache = root.path().join("debuginfod-cache");
    let cached_debug = cache
        .join("11223344556677889900aabbccddeeff")
        .join("debuginfo");
    std::fs::create_dir_all(cached_debug.parent().unwrap()).unwrap();
    std::fs::rename(detached, cached_debug).unwrap();
    let Some(mapping) = DeletedMapping::new(&module) else {
        return;
    };

    assert_deleted_symbolization_matrix(DeletedMatrixCase {
        source: "deleted mapping with debuginfod cache",
        module: &module,
        mapping: &mapping,
        debug_dirs: &[],
        debuginfod_cache: Some(&cache),
        internal,
        exported,
        internal_expected: [
            FixtureSymbol::Missing,
            FixtureSymbol::Missing,
            FixtureSymbol::Source,
        ],
    });
}

#[cfg(target_os = "linux")]
#[test]
fn mapped_build_id_is_cached_and_evicted_with_image_state() {
    if !tool_available("cc") {
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let (_, module) = compile_symbol_fixture(root.path(), &["-Wl,--build-id"]);
    let file = std::fs::File::open(&module).unwrap();
    // SAFETY: the test does not modify the fixture file while the mapping exists.
    let mapping = unsafe { memmap2::MmapOptions::new().map(&file) }.unwrap();
    let image_base = ModuleImageBase::new(mapping.as_ptr() as u64, 0);
    let mut symbolizer =
        SymbolizerWrapper::new_with_config(std::process::id(), NativeSymbolizationMode::Functions)
            .unwrap();

    let first = symbolizer
        .mapped_build_id(&module, image_base)
        .expect("mapped build ID");
    let second = symbolizer
        .mapped_build_id(&module, image_base)
        .expect("cached mapped build ID");
    assert!(first.ptr_eq(&second));

    symbolizer.evict_path_state(&module);
    let reloaded = symbolizer
        .mapped_build_id(&module, image_base)
        .expect("reloaded mapped build ID");
    assert_eq!(first, reloaded);
    assert!(!first.ptr_eq(&reloaded));
}

#[cfg(target_os = "linux")]
#[test]
fn deleted_mapping_never_reads_replacement_path() -> crate::Result<()> {
    let path = std::env::current_exe().unwrap();
    let mut symbolizer =
        SymbolizerWrapper::new_with_config(std::process::id(), NativeSymbolizationMode::Full)?;
    symbolizer.set_modules(vec![SymModule {
        path: path.clone(),
        avma_range: 1..0x1000,
        image_base: Some(ModuleImageBase::new(1, 0)),
        is_executable: true,
        backing: MappingBacking::Deleted,
        file_identity: Some(stackpulse_jit::FileIdentity {
            device: u64::MAX,
            inode: 0,
        }),
        captured_build_id: CapturedBuildId::Missing,
        captured_memory_symbols: None,
        is_python_runtime: false,
    }]);

    let mut results = Vec::new();
    symbolizer.symbolize_batch_into(&[2], &mut results);

    let state = &symbolizer.image_states[&path];
    assert!(state.function_symbols.is_attempted());
    assert!(state.function_symbols.get().is_none());
    assert!(!state.debug_file.is_attempted());
    assert!(state.symbol_map.is_attempted());
    let resolve = || panic!("failed image lookup was retried");
    let mut image = linked_resolved_image(&path, ModuleImageBase::new(1, 0));
    image.source = ResolvedImageSource::Deferred(&resolve);
    let _ = PlatformBackend::resolve(&mut symbolizer, &image);

    // Deferred lookup can run after the process and its procfs entries disappear.
    symbolizer.process = chronon_process::LinuxProcess::without_liveness_check(i32::MAX);
    let mut linked = symbolizer.modules[0].clone();
    linked.backing = MappingBacking::Linked;
    symbolizer.set_modules(vec![linked]);
    symbolizer.symbolize_batch_into(&[3], &mut results);
    assert!(symbolizer.image_states[&path].symbol_map.get().is_some());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn symbol_name_offset_boundary_conditions() {
    let data = b"symbols";
    let inside = std::str::from_utf8(&data[1..4]).unwrap();
    assert_eq!(symbol_name_offset(data, inside), Some(1..4));
    let end = std::str::from_utf8(&data[7..]).unwrap();
    assert_eq!(symbol_name_offset(data, end), Some(7..7));
    assert_eq!(symbol_name_offset(data, "elsewhere"), None);
}

#[cfg(target_os = "linux")]
#[test]
fn mapped_names_validate_bounds_and_utf8() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("names.bin");
    std::fs::write(&path, [b'f', b'n', 0xff, 0xfe]).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    // SAFETY: the test does not modify the name file while the mapping exists.
    let mmap = unsafe { memmap2::MmapOptions::new().map(&file) }.unwrap();
    let names = SymbolNames::Mapped(mmap);
    assert_eq!(names.get(&(0..2)), Some("fn"));
    assert_eq!(names.get(&(2..4)), None);
    assert_eq!(names.get(&(2..400)), None);
}

#[cfg(target_os = "linux")]
#[test]
fn dynsym_mode_does_not_attempt_debug_files() -> crate::Result<()> {
    let path = std::env::current_exe().unwrap();
    let mut symbolizer = SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Dynsym)?;
    symbolizer.set_modules(vec![test_sym_module_with_range(
        path.to_str().unwrap(),
        0x1000..0x2000,
    )]);

    let mut results = Vec::new();
    symbolizer.symbolize_batch_into(&[0x1234], &mut results);

    let state = &symbolizer.image_states[&path];
    assert!(state.function_symbols.is_attempted());
    assert!(!state.debug_file.is_attempted());
    assert!(!state.symbol_map.is_attempted());
    let resolve = || panic!("cached function table reopened the image");
    let mut image = linked_resolved_image(&path, ModuleImageBase::new(0, 0));
    image.source = ResolvedImageSource::Deferred(&resolve);
    let _ = PlatformBackend::resolve(&mut symbolizer, &image);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn test_missing_image_base_does_not_poison_symbol_cache() -> crate::Result<()> {
    let path = PathBuf::from("/tmp/libpending.so");
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.local_debug_dirs = Box::default();
    symbolizer.set_modules(vec![SymModule::new(
        path.clone(),
        0x1000..0x2000,
        None,
        true,
        false,
    )]);

    let mut results = Vec::new();
    symbolizer.symbolize_batch_into(&[0x1234], &mut results);

    assert_eq!(results.len(), 1);
    assert!(results[0].is_empty());
    assert!(!symbolizer.image_states.contains_key(&path));
    assert!(!symbolizer.contains_cached_address(0x1234));
    Ok(())
}

#[cfg(target_os = "linux")]
fn cached_two_image_symbolizer(
    second_path: &str,
) -> crate::Result<(SymbolizerWrapper, PathBuf, PathBuf)> {
    let keep = PathBuf::from("/tmp/libkeep.so");
    let second = PathBuf::from(second_path);
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.local_debug_dirs = Box::default();
    symbolizer.set_modules(vec![
        test_sym_module_with_range(keep.to_str().unwrap(), 0x1000..0x2000),
        test_sym_module_with_range(second.to_str().unwrap(), 0x3000..0x4000),
    ]);
    symbolizer.cache_insert(0x1234, &keep, SymbolsRc::default());
    symbolizer.cache_insert(0x3456, &second, SymbolsRc::default());
    Ok((symbolizer, keep, second))
}

#[cfg(target_os = "linux")]
#[test]
fn test_set_modules_evicts_changed_image_state_atomically() -> crate::Result<()> {
    let (mut symbolizer, keep, removed) = cached_two_image_symbolizer("/tmp/libremoved.so")?;
    let added = PathBuf::from("/tmp/libadded.so");

    symbolizer.set_modules(vec![
        test_sym_module_with_range(keep.to_str().unwrap(), 0x1000..0x2000),
        test_sym_module_with_range(added.to_str().unwrap(), 0x5000..0x6000),
    ]);

    assert!(symbolizer.contains_cached_address(0x1234));
    assert!(!symbolizer.contains_cached_address(0x3456));
    let keep_state = symbolizer.image_states.get(&keep).unwrap();
    assert_eq!(keep_state.cached_addresses, [0x1234]);
    assert!(!keep_state.symbol_map.is_attempted());
    assert!(!keep_state.function_symbols.is_attempted());
    assert!(!symbolizer.image_states.contains_key(&removed));
    assert!(!symbolizer.image_states.contains_key(&added));

    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn test_explicit_stale_path_evicts_entire_image_state() -> crate::Result<()> {
    let (mut symbolizer, keep, stale) = cached_two_image_symbolizer("/tmp/libstale.so")?;
    symbolizer.invalidate_paths(std::iter::once(stale.as_path()));

    assert!(symbolizer.image_states.contains_key(&keep));
    assert!(!symbolizer.image_states.contains_key(&stale));
    assert!(symbolizer.contains_cached_address(0x1234));
    assert!(!symbolizer.contains_cached_address(0x3456));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn test_update_modules_for_path_evicts_only_that_image_state() -> crate::Result<()> {
    let (mut symbolizer, keep, changed) = cached_two_image_symbolizer("/tmp/libchanged.so")?;
    symbolizer.update_modules_for_path(
        &changed,
        vec![test_sym_module_with_range(
            changed.to_str().unwrap(),
            0x5000..0x6000,
        )]
        .into_boxed_slice(),
    );

    let keep_state = symbolizer.image_states.get(&keep).unwrap();
    assert_eq!(keep_state.cached_addresses, [0x1234]);
    assert!(!keep_state.symbol_map.is_attempted());
    assert!(!symbolizer.image_states.contains_key(&changed));
    assert_eq!(
        symbolizer.find_mapping(0x5555, true),
        Some(MappingId(
            symbolizer
                .modules
                .iter()
                .position(|module| module.path == changed)
                .unwrap()
        ))
    );
    Ok(())
}

#[test]
fn set_modules_preserves_supplied_runtime_identity() -> crate::error::Result<()> {
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    let mut runtime =
        test_sym_module_with_range("/tmp/arbitrarily-renamed-runtime", 0x1000..0x2000);
    runtime.is_python_runtime = true;
    let pythonish_name = test_sym_module_with_range("/tmp/libpython3.15.so", 0x3000..0x4000);

    symbolizer.set_modules(vec![runtime, pythonish_name]);

    let runtime_images: Vec<_> = symbolizer
        .modules
        .iter()
        .map(|module| module.is_python_runtime)
        .collect();
    assert_eq!(runtime_images, [true, false]);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn unnamed_jit_ranges_shadow_ordinary_mappings_but_keep_named_functions() -> crate::Result<()> {
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.set_modules(vec![test_sym_module_with_range(
        "/ordinary.so",
        0x1000..0x2000,
    )]);
    symbolizer.set_jit_symbols(vec![
        JitSymbol {
            range: 0x1000..0x1100,
            name: Some("generated".into()),
            module: "[jit]".into(),
        },
        JitSymbol {
            range: 0x1000..0x1200,
            name: None,
            module: "[jit]".into(),
        },
    ]);
    assert_eq!(
        &*symbolizer.find_jit_symbol(0x1001).unwrap()[0].name,
        "generated"
    );
    assert!(symbolizer.find_jit_symbol(0x1150).unwrap().is_empty());
    assert!(symbolizer.module_for_address(0x1150).is_none());
    let cache = &symbolizer.resolved_jit_symbols_by_address;
    assert!(cache.single.capacity() > 0);
    assert!(cache.non_single.capacity() > 0);
    symbolizer.set_jit_symbols(Vec::new());
    let cache = &symbolizer.resolved_jit_symbols_by_address;
    assert_eq!(
        (cache.single.capacity(), cache.non_single.capacity()),
        (0, 0)
    );
    assert!(symbolizer.find_jit_symbol(0x1150).is_none());
    assert!(symbolizer.module_for_address(0x1150).is_some());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn unnamed_jit_tail_lookup_does_not_scan_preceding_functions() -> crate::Result<()> {
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    for function_count in [1, 10_000] {
        let start = 0x1000;
        let address = start + function_count * 16;
        let section_end = address + 16;
        let mut symbols: Vec<_> = (0..function_count)
            .map(|index| JitSymbol {
                range: start + index * 16..start + index * 16 + 8,
                name: Some(format!("function_{index}").into()),
                module: "[jit]".into(),
            })
            .collect();
        symbols.push(JitSymbol {
            range: start..section_end,
            name: None,
            module: "[jit]".into(),
        });
        symbolizer.set_jit_symbols(symbols);

        assert!(symbolizer.find_jit_symbol(address).unwrap().is_empty());
        assert_eq!(symbolizer.jit_symbols.examined_entries.get(), 1);
        assert_eq!(symbolizer.jit_code_ranges.examined_entries.get(), 1);
        assert!(symbolizer.module_for_address(address).is_none());
        assert_eq!(symbolizer.jit_code_ranges.examined_entries.get(), 1);

        // Repeated samples of the same unnamed code must use the address cache.
        symbolizer.jit_symbols.examined_entries.set(0);
        symbolizer.jit_code_ranges.examined_entries.set(0);
        assert!(symbolizer.find_jit_symbol(address).unwrap().is_empty());
        assert_eq!(symbolizer.jit_symbols.examined_entries.get(), 0);
        assert_eq!(symbolizer.jit_code_ranges.examined_entries.get(), 0);
        assert!(symbolizer.find_jit_symbol(section_end).is_none());

        // Reusing this address for named code must invalidate the cached miss.
        symbolizer.set_jit_symbols(vec![JitSymbol {
            range: address..section_end,
            name: Some("replacement".into()),
            module: "[jit]".into(),
        }]);
        assert_eq!(
            &*symbolizer.find_jit_symbol(address).unwrap()[0].name,
            "replacement"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn jit_ownership_precedes_cached_ordinary_results_and_restores_them_on_unregister(
) -> crate::Result<()> {
    let path = Path::new("/ordinary.so");
    let addresses = [0x1001, 0x1050];
    let ordinary = [
        SymbolsRc::from(NativeSymbol::new(
            "ordinary",
            SourceLocation::default(),
            path.display().to_string(),
            1,
        )),
        SymbolsRc::default(),
    ];
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.set_modules(vec![test_sym_module_with_range(
        "/ordinary.so",
        0x1000..0x2000,
    )]);
    for (&address, symbols) in addresses.iter().zip(&ordinary) {
        symbolizer.cache_insert(address, path, symbols.clone());
    }
    let mut results = Vec::new();
    symbolizer.symbolize_batch_into(&addresses, &mut results);
    assert!(results
        .iter()
        .zip(&ordinary)
        .all(|(actual, expected)| actual.ptr_eq(expected)));

    for name in [Some("generated"), None] {
        symbolizer.set_jit_symbols(vec![JitSymbol {
            range: 0x1000..0x1100,
            name: name.map(Arc::from),
            module: "[jit]".into(),
        }]);
        symbolizer.symbolize_batch_into(&addresses, &mut results);
        for (&address, symbols) in addresses.iter().zip(&results) {
            if let Some(name) = name {
                assert_eq!(symbols.len(), 1);
                assert_eq!(&*symbols[0].name, name);
                assert_eq!(symbols[0].offset, address - 0x1000);
            } else {
                assert!(
                    symbols.is_empty(),
                    "unnamed JIT code inherited an ordinary name"
                );
            }
        }
    }

    symbolizer.set_jit_symbols(Vec::new());
    symbolizer.symbolize_batch_into(&addresses, &mut results);
    assert!(results
        .iter()
        .zip(&ordinary)
        .all(|(actual, expected)| actual.ptr_eq(expected)));
    Ok(())
}

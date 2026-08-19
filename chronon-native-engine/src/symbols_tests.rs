use super::*;

fn module_name_rc(path: &Path) -> Rc<NativeSymbolPath> {
    NativeSymbolPath::shared(crate::path_to_name(path).into())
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
    assert_eq!(
        frame.unresolved_identity(),
        crate::UnresolvedFrameIdentity::ModuleOffset {
            module: frame.module_rc().expect("module name"),
            offset: 0x234,
        }
    );
    Ok(())
}

#[test]
fn test_is_eval_frame_tail_call_variants() {
    assert!(is_eval_frame("_TAIL_CALL_BINARY_OP.llvm.1234567890"));
    assert!(is_eval_frame("TAIL_CALL_CALL.llvm.9000656869750701268"));
    assert!(is_eval_frame("_TAIL_CALL_RESUME"));
    assert!(is_eval_frame("TAIL_CALL_CALL"));
    assert!(!is_eval_frame("some_function.llvm.123"));
}

#[test]
fn eval_frame_flag_is_limited_to_python_runtime_modules() {
    let module = NativeSymbolPath::shared("example.so".into());
    let python_symbol = build_native_symbol(
        "_TAIL_CALL_RESUME".to_owned(),
        SourceLocation::default(),
        &module,
        0,
        true,
    );
    let unrelated_symbol = build_native_symbol(
        "_TAIL_CALL_RESUME".to_owned(),
        SourceLocation::default(),
        &module,
        0,
        false,
    );

    assert!(python_symbol.is_eval_frame);
    assert!(!unrelated_symbol.is_eval_frame);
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
#[test]
fn prepare_caches_memory_backed_source_attempts() -> crate::Result<()> {
    let path = PathBuf::from("/chronon-test/deleted-native-image.so");
    assert!(!path.exists());
    let mut symbolizer = SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Full)?;
    symbolizer.set_modules(vec![SymModule {
        path: path.clone(),
        avma_range: 0x1000..0x2000,
        image_base: Some(ModuleImageBase::new(0x1000, 0)),
        is_executable: true,
        #[cfg(target_os = "linux")]
        backing: MappingBacking::Deleted,
        is_python_runtime: false,
    }]);

    symbolizer.prepare();

    let state = symbolizer.image_states.get(&path).expect("prepared image");
    assert!(state.symbol_map.is_attempted());
    assert!(state.function_symbols.is_attempted());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn lookup_without_preparation_keeps_memory_backed_recovery() -> crate::Result<()> {
    let path = PathBuf::from("/chronon-test/deleted-native-image.so");
    assert!(!path.exists());
    let mut symbolizer = SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Full)?;
    symbolizer.set_modules(vec![SymModule {
        path: path.clone(),
        avma_range: 0x1000..0x2000,
        image_base: Some(ModuleImageBase::new(0x1000, 0)),
        is_executable: true,
        #[cfg(target_os = "linux")]
        backing: MappingBacking::Deleted,
        is_python_runtime: false,
    }]);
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
fn test_mem_sym_table_lookup_covers_ranges() {
    use crate::linux::elf_loader::MemFuncSym;
    let mk = |svma_start, size, name: &str| MemFuncSym {
        svma_start,
        size,
        name: name.to_string(),
    };
    let table = MemSymTable::build(vec![
        mk(0x2000, 0x40, "two"),
        mk(0x1000, 0x80, "one"),
        mk(0x1500, 0, "gap"),
    ])
    .expect("non-empty table");

    assert_eq!(table.lookup(0x1000), Some("one"));
    assert_eq!(table.lookup(0x107f), Some("one"));
    assert_eq!(table.lookup(0x1080), None);
    assert_eq!(table.lookup(0x1500), Some("gap"));
    assert_eq!(table.lookup(0x1fff), Some("gap"));
    assert_eq!(table.lookup(0x2010), Some("two"));
    assert_eq!(table.lookup(0x3000), None);
    assert!(MemSymTable::build(vec![]).is_none());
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn test_sym_module_with_range(path: &str, avma_range: Range<u64>) -> SymModule {
    SymModule {
        path: PathBuf::from(path),
        avma_range,
        image_base: Some(ModuleImageBase::new(0, 0)),
        is_executable: true,
        #[cfg(target_os = "linux")]
        backing: MappingBacking::Linked,
        is_python_runtime: false,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn lookup_without_preparation_loads_only_addressed_image_and_reuses_map() -> crate::Result<()> {
    use wholesym::SymbolManagerConfig;

    let used = std::env::current_exe().expect("test binary path");
    let unused = PathBuf::from("/bin/sh");
    assert!(unused.exists(), "test requires /bin/sh");

    let mut symbolizer = SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Full)?;
    // Keep this regression test independent of DEBUGINFOD_URLS and macOS
    // Spotlight state. The test executable contains its own symbol data.
    symbolizer.symbol_manager = SymbolManager::with_config(SymbolManagerConfig::new());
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
    symbolizer.symbolize_batch_into(&[0x1234, 0x1234], &mut first_results);
    assert_eq!(first_results.len(), 2);
    assert!(symbolizer.symbol_map_attempted(&used));
    assert!(first_results[0].ptr_eq(&first_results[1]));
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
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn shared_symbol_maps_reuse_one_load_across_processes() -> crate::Result<()> {
    // The real binary is a convenient image that is guaranteed to exist and
    // to have something loadable for wholesym.
    let path = std::env::current_exe().expect("test binary path");
    let shared = SharedSymbolMaps::new();

    let mut first = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
    first.ensure_symbol_map_loaded(&path);
    let loaded_by_first = first.image_states[&path].symbol_map.get().cloned();

    let mut second = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
    second.ensure_symbol_map_loaded(&path);
    let loaded_by_second = second.image_states[&path].symbol_map.get().cloned();

    match (loaded_by_first, loaded_by_second) {
        (Some(a), Some(b)) => {
            assert!(
                Rc::ptr_eq(&a, &b),
                "second symbolizer should reuse the first symbolizer's map"
            );
            assert_eq!(shared.live_len(), 1);
        }
        // wholesym could not load this image here; sharing is untestable.
        _ => assert_eq!(shared.live_len(), 0),
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn shared_symbol_maps_release_maps_once_every_holder_drops() -> crate::Result<()> {
    let path = std::env::current_exe().expect("test binary path");
    let shared = SharedSymbolMaps::new();

    let mut symbolizer = SymbolizerWrapper::with_shared_symbol_maps(0, shared.clone())?;
    symbolizer.ensure_symbol_map_loaded(&path);
    drop(symbolizer);

    // Entries are weak, so nothing is retained on the cache's behalf.
    assert_eq!(shared.live_len(), 0);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn shared_symbol_maps_do_not_alias_distinct_files_at_one_path() {
    let dir = std::env::temp_dir().join(format!("chronon-image-key-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("image");

    std::fs::write(&path, b"first").expect("write");
    let first = ImageKey::for_path(&path).expect("key for first file");
    std::fs::remove_file(&path).expect("remove");
    std::fs::write(&path, b"second-with-different-length").expect("rewrite");
    let second = ImageKey::for_path(&path).expect("key for second file");
    let _ = std::fs::remove_dir_all(&dir);

    assert_ne!(
        first, second,
        "replacing the file at a path must not reuse the cached map"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct TestBackend;

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl SymbolizationBackend for TestBackend {
    const EXECUTABLE_ONLY: bool = true;
    const CACHE_MISSING_IMAGE_BASE: bool = false;

    fn resolve(_: &mut SymbolizerWrapper, _: &ResolvedImage) -> Vec<NativeSymbol> {
        Vec::new()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct PanicBackend;

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl SymbolizationBackend for PanicBackend {
    const EXECUTABLE_ONLY: bool = true;
    const CACHE_MISSING_IMAGE_BASE: bool = false;

    fn resolve(_: &mut SymbolizerWrapper, _: &ResolvedImage) -> Vec<NativeSymbol> {
        panic!("cached address reached backend")
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn shared_batch_driver_caches_results_in_image_state() -> crate::Result<()> {
    let path = PathBuf::from("/tmp/libcached.so");
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.set_modules(vec![SymModule {
        path: path.clone(),
        avma_range: 0x1000..0x2000,
        image_base: Some(ModuleImageBase::new(0x1000, 0)),
        is_executable: true,
        #[cfg(target_os = "linux")]
        backing: MappingBacking::Linked,
        is_python_runtime: false,
    }]);

    let mut results = Vec::new();
    symbolizer.symbolize_batch_with::<TestBackend>(&[0x1234, 0x1234], &mut results);

    assert_eq!(results.len(), 2);
    assert!(results[0].ptr_eq(&results[1]));
    assert_eq!(symbolizer.image_states[&path].cached_addresses, [0x1234]);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn resolved_symbol_cache_bypasses_mapping_and_backend() -> crate::Result<()> {
    let path = PathBuf::from("/tmp/libcached.so");
    let symbols = symbols_rc(Vec::new());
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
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
        symbols_rc(Vec::new()),
        symbols_rc(vec![make_symbol("one")]),
        symbols_rc(vec![make_symbol("outer"), make_symbol("inline")]),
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

#[test]
fn test_build_id_path_construction() {
    // Test the hex encoding and path construction logic used by lookup_local_debug_file
    // Build ID: 00db9c4d7f584f8f622578265ba9abd86723710f (20 bytes)
    let build_id: Vec<u8> = vec![
        0x00, 0xdb, 0x9c, 0x4d, 0x7f, 0x58, 0x4f, 0x8f, 0x62, 0x25, 0x78, 0x26, 0x5b, 0xa9, 0xab,
        0xd8, 0x67, 0x23, 0x71, 0x0f,
    ];

    let hex_id: String = build_id.iter().fold(String::new(), |mut s, b| {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
        s
    });
    assert_eq!(hex_id, "00db9c4d7f584f8f622578265ba9abd86723710f");

    let (dir_part, file_part) = (&hex_id[..2], &hex_id[2..]);
    assert_eq!(dir_part, "00");
    assert_eq!(file_part, "db9c4d7f584f8f622578265ba9abd86723710f");

    // Verify path construction matches expected .build-id layout
    let base_dir = PathBuf::from("/usr/lib/debug");
    let path = base_dir
        .join(".build-id")
        .join(dir_part)
        .join(format!("{file_part}.debug"));
    assert_eq!(
        path,
        PathBuf::from("/usr/lib/debug/.build-id/00/db9c4d7f584f8f622578265ba9abd86723710f.debug")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn test_lookup_local_debug_file_uses_configured_root() {
    let root = tempfile::tempdir().unwrap();
    let debug_root = root.path().join("custom-debug-root");
    let build_id = "00db9c4d7f584f8f622578265ba9abd86723710f";
    let debug_file = debug_root
        .join(".build-id")
        .join("00")
        .join("db9c4d7f584f8f622578265ba9abd86723710f.debug");

    std::fs::create_dir_all(debug_file.parent().unwrap()).unwrap();
    std::fs::write(&debug_file, b"not-empty").unwrap();

    let found = lookup_local_debug_file(build_id, std::slice::from_ref(&debug_root));
    assert_eq!(found, Some(debug_file));
}

#[cfg(target_os = "linux")]
fn run_tool(command: &mut std::process::Command) -> bool {
    command.status().is_ok_and(|status| status.success())
}

#[cfg(target_os = "linux")]
fn tool_available(program: &str) -> bool {
    std::process::Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

#[cfg(target_os = "linux")]
#[test]
fn elf_function_table_can_read_only_dynsym() {
    if !tool_available("cc") {
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("fixture.c");
    let module = root.path().join("libfixture.so");
    std::fs::write(
        &source,
        br#"
            static __attribute__((noinline)) int internal_function(void) { return 1; }
            __attribute__((visibility("default"), noinline))
            int exported_function(void) { return internal_function(); }
        "#,
    )
    .unwrap();
    assert!(run_tool(
        std::process::Command::new("cc")
            .arg("-shared")
            .arg("-fPIC")
            .arg("-o")
            .arg(&module)
            .arg(&source)
    ));

    let all = elf_function_table(&module, ElfSymbolScope::All).unwrap();
    let dynamic = elf_function_table(&module, ElfSymbolScope::Dynamic).unwrap();
    let contains = |table: &MemSymTable, expected: &str| {
        table.entries().any(|(_, name)| name == Some(expected))
    };

    assert!(contains(&all, "exported_function"));
    assert!(contains(&all, "internal_function"));
    assert!(contains(&dynamic, "exported_function"));
    assert!(!contains(&dynamic, "internal_function"));
}

#[cfg(target_os = "linux")]
#[test]
fn functions_mode_uses_detached_symbol_table() {
    if !tool_available("cc") || !tool_available("objcopy") || !tool_available("strip") {
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("fixture.c");
    let module = root.path().join("libfixture.so");
    let detached = root.path().join("libfixture.so.debug");
    std::fs::write(
        &source,
        br#"
            static __attribute__((noinline)) int internal_function(void) { return 1; }
            __attribute__((visibility("default"), noinline))
            int exported_function(void) { return internal_function(); }
        "#,
    )
    .unwrap();
    assert!(run_tool(
        std::process::Command::new("cc")
            .arg("-shared")
            .arg("-fPIC")
            .arg("-Wl,--build-id=0x11223344556677889900aabbccddeeff")
            .arg("-o")
            .arg(&module)
            .arg(&source)
    ));
    assert!(run_tool(
        std::process::Command::new("objcopy")
            .arg("--only-keep-debug")
            .arg(&module)
            .arg(&detached)
    ));
    assert!(run_tool(
        std::process::Command::new("strip")
            .arg("--strip-unneeded")
            .arg(&module)
    ));
    let debug_file = root
        .path()
        .join(".build-id/11/223344556677889900aabbccddeeff.debug");
    std::fs::create_dir_all(debug_file.parent().unwrap()).unwrap();
    std::fs::copy(detached, &debug_file).unwrap();

    let mut symbolizer =
        SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Functions).unwrap();
    symbolizer.local_debug_dirs = vec![root.path().to_path_buf()].into_boxed_slice();
    symbolizer.ensure_function_symbols_loaded(
        &module,
        ModuleImageBase::new(0, 0),
        ElfSymbolScope::All,
        MappingBacking::Linked,
    );

    let table = symbolizer.image_states[&module]
        .function_symbols
        .get()
        .expect("detached symbol table");
    assert!(table
        .entries()
        .any(|(_, name)| name == Some("internal_function")));
}

#[cfg(target_os = "linux")]
#[test]
fn deleted_mapping_never_reads_replacement_path() -> crate::Result<()> {
    let path = std::env::current_exe().unwrap();
    let mut symbolizer =
        SymbolizerWrapper::new_with_config(i32::MAX as u32, NativeSymbolizationMode::Functions)?;
    symbolizer.set_modules(vec![SymModule {
        path: path.clone(),
        avma_range: 1..0x1000,
        image_base: Some(ModuleImageBase::new(1, 0)),
        is_executable: true,
        backing: MappingBacking::Deleted,
        is_python_runtime: false,
    }]);

    symbolizer.prepare();

    let state = &symbolizer.image_states[&path];
    assert!(state.function_symbols.is_attempted());
    assert!(state.function_symbols.get().is_none());
    assert!(!state.debug_file.is_attempted());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "manual retained-memory benchmark"]
fn manual_symbol_cache_memory() -> crate::Result<()> {
    use object::{Object, ObjectSection};
    use wholesym::SymbolManagerConfig;

    fn rss_anon_kib() -> usize {
        std::fs::read_to_string("/proc/self/status")
            .expect("status")
            .lines()
            .find(|line| line.starts_with("RssAnon:"))
            .and_then(|line| line.split_whitespace().nth(1))
            .expect("RssAnon")
            .parse()
            .expect("RssAnon number")
    }

    let path = PathBuf::from(std::env::var("CHRONON_BENCH_ELF").expect("ELF path"));
    let count: usize = std::env::var("CHRONON_BENCH_COUNT")
        .expect("address count")
        .parse()
        .expect("address count number");
    let bytes = std::fs::read(&path).expect("read ELF");
    let object = object::File::parse(&*bytes).expect("parse ELF");
    let text = object.section_by_name(".text").expect(".text section");
    assert!(text.size() >= count as u64, ".text too small");
    let addresses: Vec<u64> = (text.address()..text.address() + count as u64).collect();

    let mut symbolizer =
        SymbolizerWrapper::new_with_config(0, NativeSymbolizationMode::Dynsym)?;
    symbolizer.symbol_manager = SymbolManager::with_config(SymbolManagerConfig::new());
    symbolizer.set_modules(vec![SymModule::new(
        path,
        0..u64::MAX,
        Some((0, 0)),
        true,
        false,
    )]);
    symbolizer.prepare();
    let before = rss_anon_kib();
    let started = Instant::now();
    let mut results = Vec::new();
    let mut resolved = 0usize;
    for chunk in addresses.chunks(1024) {
        symbolizer.symbolize_batch_into(chunk, &mut results);
        resolved += results.iter().filter(|result| !result.is_empty()).count();
    }
    println!(
        "MEMORY count={count} resolved={resolved} elapsed_ms={} rss_anon_kib={}",
        started.elapsed().as_millis(),
        rss_anon_kib() - before,
    );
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

    symbolizer.prepare();

    let state = &symbolizer.image_states[&path];
    assert!(state.function_symbols.is_attempted());
    assert!(!state.debug_file.is_attempted());
    assert!(!state.symbol_map.is_attempted());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn test_missing_image_base_does_not_poison_symbol_cache() -> crate::Result<()> {
    let path = PathBuf::from("/tmp/libpending.so");
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.local_debug_dirs = Box::default();
    symbolizer.set_modules(vec![SymModule {
        path: path.clone(),
        avma_range: 0x1000..0x2000,
        image_base: None,
        is_executable: true,
        #[cfg(target_os = "linux")]
        backing: MappingBacking::Linked,
        is_python_runtime: false,
    }]);

    let mut results = Vec::new();
    symbolizer.symbolize_batch_into(&[0x1234], &mut results);

    assert_eq!(results.len(), 1);
    assert!(results[0].is_empty());
    assert!(!symbolizer.image_states.contains_key(&path));
    assert!(!symbolizer.contains_cached_address(0x1234));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn test_set_modules_evicts_changed_image_state_atomically() -> crate::Result<()> {
    let keep = PathBuf::from("/tmp/libkeep.so");
    let removed = PathBuf::from("/tmp/libremoved.so");
    let added = PathBuf::from("/tmp/libadded.so");

    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.local_debug_dirs = Box::default();
    symbolizer.modules = vec![
        test_sym_module_with_range(keep.to_str().unwrap(), 0x1000..0x2000),
        test_sym_module_with_range(removed.to_str().unwrap(), 0x3000..0x4000),
    ];
    let keep_symbol = symbols_rc(vec![build_native_symbol(
        "cached".to_string(),
        SourceLocation::default(),
        &module_name_rc(&keep),
        0,
        false,
    )]);
    symbolizer.cache_insert(0x1234, &keep, keep_symbol);
    symbolizer.cache_insert(0x3456, &removed, symbols_rc(Vec::new()));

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

    let mut results = Vec::new();
    symbolizer.symbolize_batch_with::<PanicBackend>(&[0x1234], &mut results);
    assert_eq!(results.len(), 1);
    assert!(symbolizer
        .cached_symbols_by_address(0x1234)
        .unwrap()
        .ptr_eq(&results[0]));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn test_explicit_stale_path_evicts_entire_image_state() -> crate::Result<()> {
    let keep = PathBuf::from("/tmp/libkeep.so");
    let stale = PathBuf::from("/tmp/libstale.so");
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.local_debug_dirs = Box::default();
    symbolizer.set_modules(vec![
        test_sym_module_with_range(keep.to_str().unwrap(), 0x1000..0x2000),
        test_sym_module_with_range(stale.to_str().unwrap(), 0x3000..0x4000),
    ]);
    symbolizer.cache_insert(0x1234, &keep, symbols_rc(Vec::new()));
    symbolizer.cache_insert(0x3456, &stale, symbols_rc(Vec::new()));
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
    let keep = PathBuf::from("/tmp/libkeep.so");
    let changed = PathBuf::from("/tmp/libchanged.so");
    let mut symbolizer = SymbolizerWrapper::new(0)?;
    symbolizer.local_debug_dirs = Box::default();
    symbolizer.set_modules(vec![
        test_sym_module_with_range(keep.to_str().unwrap(), 0x1000..0x2000),
        test_sym_module_with_range(changed.to_str().unwrap(), 0x3000..0x4000),
    ]);
    symbolizer.cache_insert(0x1234, &keep, symbols_rc(Vec::new()));
    symbolizer.cache_insert(0x3456, &changed, symbols_rc(Vec::new()));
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

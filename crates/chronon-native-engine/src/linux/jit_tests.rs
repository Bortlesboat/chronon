use super::*;
use crate::linux::elf_loader::find_section_range;
use crate::{FramehopSectionData, NativeConfig};
use chronon_process::CapturedRegs;

fn compiled_image(cfa_offset: u8) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("overlay");
    let assembly = dir.path().join("overlay.S");
    std::fs::write(&assembly, stackpulse_jit::fixtures::GDB_JIT_OVERLAY_SOURCE).unwrap();
    let compiled = std::process::Command::new("cc")
        .args([
            "-nostdlib",
            "-no-pie",
            "-Wl,--build-id=none",
            "-Wl,--no-eh-frame-hdr",
            "-DFUNCTION_NAME=overlay",
            "-Wl,-e,overlay",
            "-Wl,-Ttext=0x8000",
            "-Wl,--section-start=.eh_frame=0x9000",
        ])
        .arg(format!("-DCFA_OFFSET={cfa_offset}"))
        .arg(assembly)
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    std::fs::read(output).unwrap()
}

fn live_cfi(image: &[u8]) -> (usize, &[u8]) {
    let elf = goblin::elf::Elf::parse(image).unwrap();
    let section = elf
        .section_headers
        .iter()
        .find(|section| elf.shdr_strtab.get_at(section.sh_name) == Some(".eh_frame"))
        .unwrap();
    let start = section.sh_offset as usize;
    (
        section.sh_addr as usize,
        &image[start..start + section.sh_size as usize],
    )
}

fn overlay_module(cfa_offset: Option<u8>) -> framehop::Module<FramehopSectionData> {
    let image = compiled_image(cfa_offset.unwrap_or(48));
    let elf = goblin::elf::Elf::parse(&image).unwrap();
    let text = find_section_range(".text", &elf).unwrap();
    let (cfi_address, cfi) = live_cfi(&image);
    framehop::Module::new(
        "overlay".into(),
        text.clone(),
        text.start,
        framehop::ExplicitModuleSectionInfo {
            base_svma: text.start,
            text_svma: Some(text),
            text: None,
            stubs_svma: None,
            stub_helper_svma: None,
            got_svma: None,
            unwind_info: None,
            eh_frame_svma: Some(cfi_address as u64..cfi_address as u64 + cfi.len() as u64),
            eh_frame: cfa_offset.map(|_| crate::linux::ElfSectionData::owned(cfi.to_vec())),
            eh_frame_hdr_svma: None,
            eh_frame_hdr: None,
            debug_frame: None,
            text_segment_svma: None,
            text_segment: None,
        },
    )
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn jit_overlay_preserves_ordinary_rules_and_retry_counts_only_final_attempt() {
    let mut core = NativeUnwinderCore::new(NativeConfig::default());
    let regs = CapturedRegs::X86_64(chronon_process::X86_64Regs {
        rip: 0x8001,
        rsp: 0x1000,
        rbp: 0,
        rax: 0,
        rbx: 0,
        rcx: 0,
        rdx: 0,
        rsi: 0,
        rdi: 0,
        r8: 0,
        r9: 0,
        r10: 0,
        r11: 0,
        r12: 0,
        r13: 0,
        r14: 0,
        r15: 0,
    });
    let mut read = |address| {
        Ok::<_, ()>(match address {
            0x1000 => 0xa000,
            0x1028 => 0xb000,
            _ => 0,
        })
    };
    let jit_path = PathBuf::from("[jit-test]");
    core.replace_framehop_modules(vec![overlay_module(Some(8))]);
    core.add_jit_modules_for_path(
        jit_path.clone(),
        vec![overlay_module(None)].into_boxed_slice(),
    );
    let is_python_runtime = |address| (0x8000..0x8100).contains(&address);
    let initial = core
        .unwind_with_memory_reader_raw_lazy(&regs, &mut read, |_| None, is_python_runtime)
        .unwrap();
    assert_eq!(
        initial.frames.len(),
        1,
        "missing JIT CFI must not use ordinary CFI"
    );
    assert!(!initial.frames[0].is_python_runtime);
    assert_eq!(core.jit_refresh_address(), Some(0x8001));

    core.add_jit_modules_for_path(
        jit_path.clone(),
        vec![overlay_module(Some(48))].into_boxed_slice(),
    );
    let retried = core
        .retry_with_memory_reader_raw_lazy(&regs, &mut read, |_| None, is_python_runtime)
        .unwrap();
    assert!(!retried.frames[0].is_python_runtime);
    assert_eq!(retried.frames[1].pc, 0xafff);
    assert_eq!(core.stats().frames_unwound(), retried.frames.len() as u64);
    assert_eq!(core.jit_refresh_address(), None);

    core.remove_jit_modules_for_paths(&HashSet::from_iter([jit_path]));
    let ordinary = core
        .unwind_with_memory_reader_raw_lazy(&regs, &mut read, |_| None, is_python_runtime)
        .unwrap();
    assert!(ordinary.frames[0].is_python_runtime);
    assert_eq!(ordinary.frames[1].pc, 0x9fff);
}

#[test]
fn deferred_symbol_snapshots_keep_names_after_address_reuse() {
    let snapshots = ["first", "other"].map(|name| {
        vec![JitSymbol {
            range: 0x8000..0x8100,
            name: Some(name.into()),
            module: "[jit-test]".into(),
        }]
    });
    let mut symbolizer = crate::symbols::SymbolizerWrapper::new(0).unwrap();
    let mut resolved = Vec::new();
    let mut historical = Vec::new();
    for (snapshot, name) in snapshots.iter().zip(["first", "other"]) {
        let transferred = snapshot.clone();
        assert!(Arc::ptr_eq(
            snapshot[0].name.as_ref().unwrap(),
            transferred[0].name.as_ref().unwrap(),
        ));
        assert!(Arc::ptr_eq(&snapshot[0].module, &transferred[0].module));
        symbolizer.set_jit_symbols(transferred);
        symbolizer.symbolize_batch_into(&[0x8001], &mut resolved);
        assert_eq!(&*resolved[0][0].name, name);
        historical.push(resolved[0].clone());
    }
    assert_eq!(&*historical[0][0].name, "first");
    assert_eq!(&*historical[1][0].name, "other");
}

#[test]
fn configured_memory_reader_survives_handle_invalidation() {
    use chronon_process::{LinuxMemoryReader, ProcessAttachOptions};
    let value = 0x1234_5678_u64;
    for selected in [
        LinuxMemoryReader::ProcMem,
        LinuxMemoryReader::ProcessVmReadv,
    ] {
        let options = ProcessAttachOptions::default().with_memory_reader(selected);
        let process = LinuxProcess::with_options(std::process::id() as i32, options).unwrap();
        let memory = JitMemory(process.clone());
        for _ in 0..2 {
            let mut bytes = [0; 8];
            memory
                .read(&value as *const u64 as u64, &mut bytes)
                .unwrap();
            assert_eq!(u64::from_ne_bytes(bytes), value);
            assert_eq!(memory.0.chosen_reader(), selected);
            process.invalidate_memory_handles();
        }
    }
}

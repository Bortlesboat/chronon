#![allow(dead_code)]

use std::path::Path;
use std::rc::Rc;

use tempfile::{NamedTempFile, TempDir};

use chronon::{FrameInfo, FrameList, LocationInfo, ThreadStatus};
use chronon_formats::collectors::{CaptureMetadata, Collector, ProcessCaptureInfo};

pub(crate) use crate::common::read_json_file;

pub(crate) fn make_frame(func: &str, file: &str, lineno: i32) -> FrameInfo {
    FrameInfo {
        file_name: file.into(),
        location: LocationInfo {
            lineno,
            end_lineno: lineno,
            column: 0,
            end_column: 0,
        },
        func_name: func.into(),
        opcode: None,
        is_entry: false,
        basename_start: chronon_process::basename_start(file),
    }
}

pub(crate) fn make_frame_list(frames: &[FrameInfo]) -> FrameList {
    FrameList::owned(frames.to_vec())
}

/// User code + frozen importlib + synthetic `<import …>` + importlib/ path frame.
/// Used by every collector's `hide_importlib` test.
pub(crate) fn importlib_mixed_frames() -> Vec<FrameInfo> {
    vec![
        make_frame("user_func", "app.py", 10),
        make_frame(
            "_find_and_load_unlocked",
            "<frozen importlib._bootstrap>",
            1170,
        ),
        FrameInfo::synthetic("<import foo.bar>"),
        make_frame(
            "find_spec",
            "/usr/lib/python3.15/importlib/_bootstrap_external.py",
            1604,
        ),
    ]
}

/// Stack made entirely of frames that `hide_importlib` will drop. Used to
/// verify collectors don't emit phantom empty/state-only samples when every
/// frame is filtered out.
pub(crate) fn importlib_only_frames() -> Vec<FrameInfo> {
    vec![
        make_frame(
            "_find_and_load_unlocked",
            "<frozen importlib._bootstrap>",
            1170,
        ),
        make_frame(
            "_call_with_frames_removed",
            "<frozen importlib._bootstrap>",
            488,
        ),
        make_frame(
            "find_spec",
            "/usr/lib/python3.15/importlib/_bootstrap_external.py",
            1604,
        ),
    ]
}

pub(crate) fn make_combined_frame_list(
    mut fresh: Vec<FrameInfo>,
    cached: Vec<FrameInfo>,
    cached_start_idx: usize,
) -> FrameList {
    fresh.extend(cached.into_iter().skip(cached_start_idx));
    FrameList::owned(fresh)
}

pub(crate) fn temp_output_path() -> (NamedTempFile, String) {
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();
    (temp_file, path)
}

/// A destination path inside a fresh temp directory that does **not** yet exist.
///
/// Unlike [`temp_output_path`], nothing is created at the returned path, so a
/// collector that never renames its sidecar leaves the destination absent.
pub(crate) fn absent_output_path() -> (TempDir, String) {
    let dir = tempfile::tempdir().expect("Failed to create temp dir");
    let path = dir.path().join("profile.out").to_string_lossy().to_string();
    (dir, path)
}

/// Count files in `path`'s parent directory whose name marks them a collector
/// temporary sidecar (`.<suffix>.tmp.<pid>.<id>`, including `.snap.tmp.`
/// variants). The reserved name is short and destination-independent, so this
/// matches any dot-prefixed `.tmp.` file in the directory. Used to assert a
/// failed or dropped run leaves no orphan.
pub(crate) fn leftover_temp_sidecars(path: &str) -> Vec<String> {
    let dest = Path::new(path);
    let Some(parent) = dest.parent() else {
        return Vec::new();
    };
    let Ok(entries) = parent.read_dir() else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with('.') && name.contains(".tmp."))
        .collect()
}

/// Assert that finalizing a collector onto a path already occupied by a
/// directory fails cleanly: the rename reports `IsADirectory`, the directory
/// survives, and no temporary sidecar is orphaned. `build` constructs the
/// collector for the (directory) destination path — collectors bind their
/// output either at construction or at `finish`, so the path is handed in here.
pub(crate) fn assert_finish_onto_directory_is_clean<F>(build: F)
where
    F: FnOnce(&str) -> Box<dyn Collector>,
{
    // GIVEN a destination that is a pre-existing directory, so the finalize
    // rename cannot succeed.
    let dir = TempDir::new().expect("Failed to create temp dir");
    let output_path = dir.path().join("profile.out");
    std::fs::create_dir(&output_path).expect("Failed to create blocking directory");
    let output_path = output_path.to_string_lossy().to_string();

    let mut collector = build(&output_path);
    let frames = vec![make_frame("worker", "app.py", 10)];
    collector
        .collect(
            1,
            1,
            1_000_000,
            &make_frame_list(&frames),
            ThreadStatus::ON_CPU,
        )
        .unwrap();

    // WHEN finish fails to rename onto the directory THEN the directory survives
    // and no sidecar leaks.
    let err = collector.finish(&output_path).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::IsADirectory);
    assert!(std::path::Path::new(&output_path).is_dir());
    assert!(leftover_temp_sidecars(&output_path).is_empty());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
use chronon::{HybridFrame, NativeFrame};
use chronon_unwind::{NativeFrameResolution, NativeSymbol, NativeSymbolFlags, SourceLocation};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn make_hybrid_python_frame(func: &str, file: &str, lineno: i32) -> HybridFrame {
    HybridFrame::Python(make_frame(func, file, lineno))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn make_hybrid_native_frame_with_symbol(
    name: &str,
    module: &str,
    line: Option<u32>,
    pc: u64,
) -> HybridFrame {
    make_hybrid_native_frame_with_symbol_flags(name, module, line, pc, false)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn make_hybrid_native_frame_with_symbol_flags(
    name: &str,
    module: &str,
    line: Option<u32>,
    pc: u64,
    is_python_runtime: bool,
) -> HybridFrame {
    HybridFrame::Native(NativeFrame {
        pc,
        resolution: NativeFrameResolution::Symbol(
            NativeSymbol::with_flags(
                name,
                SourceLocation {
                    line,
                    ..Default::default()
                },
                module,
                0,
                NativeSymbolFlags {
                    is_python_runtime,
                    ..Default::default()
                },
            )
            .into(),
        ),
        is_python_runtime: false,
        kind: Default::default(),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) struct NativeFrameDetails<'a> {
    pub(crate) name: &'a str,
    pub(crate) module: &'a str,
    pub(crate) file: Option<&'a str>,
    pub(crate) line: Option<u32>,
    pub(crate) column: Option<u32>,
    pub(crate) function_start_line: Option<u32>,
    pub(crate) function_start_column: Option<u32>,
    pub(crate) offset: u64,
    pub(crate) pc: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn make_hybrid_native_frame_with_details(
    details: NativeFrameDetails<'_>,
) -> HybridFrame {
    HybridFrame::Native(NativeFrame {
        pc: details.pc,
        resolution: NativeFrameResolution::Symbol(
            NativeSymbol::with_flags(
                details.name,
                SourceLocation {
                    file: details.file.map(Rc::from),
                    line: details.line,
                    column: details.column,
                    function_start_line: details.function_start_line,
                    function_start_column: details.function_start_column,
                },
                details.module,
                details.offset,
                NativeSymbolFlags::default(),
            )
            .into(),
        ),
        is_python_runtime: false,
        kind: Default::default(),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn make_hybrid_native_frame_no_symbol(pc: u64) -> HybridFrame {
    HybridFrame::Native(NativeFrame {
        pc,
        resolution: NativeFrameResolution::Unknown,
        is_python_runtime: false,
        kind: Default::default(),
    })
}

pub(crate) fn collect_n_samples_with_pid<C: Collector>(
    collector: &mut C,
    n: u64,
    process_id: i32,
    thread_id: u64,
    frame_list: &FrameList,
    status: ThreadStatus,
) {
    for i in 0..n {
        collector
            .collect(
                process_id,
                thread_id,
                1_000_000 + i * 1000,
                frame_list,
                status,
            )
            .unwrap();
    }
}

pub(crate) fn collect_n_samples<C: Collector>(
    collector: &mut C,
    n: u64,
    thread_id: u64,
    frame_list: &FrameList,
    status: ThreadStatus,
) {
    collect_n_samples_with_pid(collector, n, 1, thread_id, frame_list, status);
}

pub(crate) fn capture_metadata_with_names(names: &[(i32, &str)]) -> CaptureMetadata {
    CaptureMetadata {
        profiler_version: None,
        processes: names
            .iter()
            .map(|(pid, name)| ProcessCaptureInfo {
                pid: u32::try_from(*pid).expect("test pid is non-negative"),
                name: Some((*name).to_string()),
                ..ProcessCaptureInfo::default()
            })
            .collect(),
    }
}

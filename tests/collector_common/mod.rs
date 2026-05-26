#![allow(dead_code)]

use std::rc::Rc;

use tempfile::NamedTempFile;

use chronon::python::stack::ThreadStatus;
use chronon::types::{FrameInfo, FrameList, LocationInfo};
use chronon_formats::collectors::Collector;

pub fn read_json_file(path: &str) -> serde_json::Value {
    let content = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("Failed to read file '{path}': {e}"));
    serde_json::from_str(&content).unwrap_or_else(|e| {
        panic!(
            "Failed to parse JSON: {}\nContent preview: {}",
            e,
            &content[..content.len().min(500)]
        )
    })
}

pub fn make_frame(func: &str, file: &str, lineno: i32) -> FrameInfo {
    FrameInfo::new(
        file,
        LocationInfo {
            lineno,
            end_lineno: lineno,
            column: 0,
            end_column: 0,
        },
        func,
        None,
        false,
    )
}

pub fn make_frame_list(frames: &[FrameInfo]) -> FrameList {
    FrameList::owned(frames.to_vec())
}

/// User code + frozen importlib + synthetic `<import …>` + importlib/ path frame.
/// Used by every collector's `hide_importlib` test.
pub fn importlib_mixed_frames() -> Vec<FrameInfo> {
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
pub fn importlib_only_frames() -> Vec<FrameInfo> {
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

pub fn make_chain_frame_list(
    fresh: Vec<FrameInfo>,
    cached: Vec<FrameInfo>,
    cached_start_idx: usize,
) -> FrameList {
    FrameList::chain(fresh, Rc::new(cached), cached_start_idx)
}

pub fn temp_output_path() -> (NamedTempFile, String) {
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let path = temp_file.path().to_string_lossy().to_string();
    (temp_file, path)
}

#[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
use chronon::{HybridFrame, NativeFrame, NativeSymbol};

#[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
pub fn make_hybrid_python_frame(func: &str, file: &str, lineno: i32) -> HybridFrame {
    HybridFrame::Python(make_frame(func, file, lineno))
}

#[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
pub fn make_hybrid_native_frame_with_symbol(
    name: &str,
    module: &str,
    line: Option<u32>,
    pc: u64,
) -> HybridFrame {
    let module_basename_start = chronon_unwind::native::basename_start(module);
    HybridFrame::Native(NativeFrame {
        pc,
        sp: 0,
        symbol: Some(NativeSymbol {
            name: Rc::from(name),
            module: Rc::from(module),
            file: None,
            line,
            column: None,
            function_start_line: None,
            function_start_column: None,
            module_basename_start,
            file_basename_start: 0,
            offset: 0,
            is_eval_frame: false,
            should_ignore: false,
        }),
        is_python_runtime: false,
    })
}

#[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
pub struct NativeFrameDetails<'a> {
    pub name: &'a str,
    pub module: &'a str,
    pub file: Option<&'a str>,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub function_start_line: Option<u32>,
    pub function_start_column: Option<u32>,
    pub offset: u64,
    pub pc: u64,
}

#[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
pub fn make_hybrid_native_frame_with_details(details: NativeFrameDetails<'_>) -> HybridFrame {
    let module_basename_start = chronon_unwind::native::basename_start(details.module);
    let file_basename_start = details
        .file
        .map_or(0, chronon_unwind::native::basename_start);
    HybridFrame::Native(NativeFrame {
        pc: details.pc,
        sp: 0,
        symbol: Some(NativeSymbol {
            name: Rc::from(details.name),
            module: Rc::from(details.module),
            file: details.file.map(Rc::from),
            line: details.line,
            column: details.column,
            function_start_line: details.function_start_line,
            function_start_column: details.function_start_column,
            module_basename_start,
            file_basename_start,
            offset: details.offset,
            is_eval_frame: false,
            should_ignore: false,
        }),
        is_python_runtime: false,
    })
}

#[cfg(all(feature = "native", any(target_os = "linux", target_os = "macos")))]
pub fn make_hybrid_native_frame_no_symbol(pc: u64) -> HybridFrame {
    HybridFrame::Native(NativeFrame {
        pc,
        sp: 0,
        symbol: None,
        is_python_runtime: false,
    })
}

pub fn collect_n_samples_with_pid<C: Collector>(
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

pub fn collect_n_samples<C: Collector>(
    collector: &mut C,
    n: u64,
    thread_id: u64,
    frame_list: &FrameList,
    status: ThreadStatus,
) {
    collect_n_samples_with_pid(collector, n, 0, thread_id, frame_list, status);
}

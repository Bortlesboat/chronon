#[cfg(any(target_os = "linux", target_os = "macos"))]
use chronon::{FrameList, FrameRef, HybridFrame, InterpreterResult};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use chronon_unwind::ThreadInfo;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;

use super::support::*;

/// Scripts for native unwinding tests
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native_scripts {
    /// Single thread with 4-deep call stack using functools.partial
    pub(super) const SINGLE_THREAD: &str = r#"
import socket
import functools
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    second_func()

def second_func():
    third_func()

def third_func():
    p = functools.partial(fourth_func)
    p()

def fourth_func():
    sock.sendall(b"ready")
    time.sleep(1000)

first_func()
"#;

    /// Multiple threads: main + 2 workers
    pub(super) const MULTIPLE_THREADS: &str = r#"
import socket
import functools
import threading
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

threads_ready = 0

def thread_func_1():
    thread_func_2()

def thread_func_2():
    p = functools.partial(thread_func_3)
    p()

def thread_func_3():
    global threads_ready
    threads_ready += 1
    time.sleep(1000)

def first_func():
    second_func()

def second_func():
    third_func()

def third_func():
    threads = [threading.Thread(target=thread_func_1) for _ in range(2)]
    for t in threads:
        t.start()
    while threads_ready != 2:
        time.sleep(0.01)
    sock.sendall(b"ready")
    time.sleep(1000)

first_func()
"#;

    /// Numba fixture that signals readiness only after compiling the kernel,
    /// then keeps executing JIT code long enough for repeated live samples.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    pub(super) const NUMBA_JIT: &str = r#"
import math
import os
import socket
os.environ["NUMBA_DEBUGINFO"] = "1"
import numpy as np
from numba import njit

sock = socket.create_connection(('localhost', {port}))

@njit(nogil=True, fastmath=True)
def chronon_numba_kernel(values, iterations):
    total = 0.0
    for repeat in range(iterations):
        for value in values:
            total += math.sin(value + repeat * 1e-9) ** 2
    return total

def python_caller(values):
    sock.sendall(b"ready")
    while True:
        chronon_numba_kernel(values, 50_000)

values = np.linspace(0.0, 10.0, 2_000)
chronon_numba_kernel(values, 1)
python_caller(values)
"#;
}

/// Extract Python function names from a thread's frames (excludes native frames)
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn get_python_funcs(thread: &ThreadInfo) -> Vec<String> {
    thread
        .stack
        .iter_all()
        .filter(|frame| matches!(frame, FrameRef::Python(_)))
        .map(|f| f.func_name().to_string())
        .collect()
}

/// Extract Python function names from stack frames
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn get_hybrid_python_funcs(thread: &ThreadInfo) -> Option<Vec<String>> {
    let funcs: Vec<String> = thread
        .stack
        .iter_all()
        .filter(|frame| matches!(frame, FrameRef::Python(_)))
        .map(|f| f.func_name().to_string())
        .collect();
    if funcs.is_empty() {
        None
    } else {
        Some(funcs)
    }
}

/// Count native frames in stack
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn count_native_frames(thread: &ThreadInfo) -> usize {
    thread.stack.iter_all().filter(FrameRef::is_native).count()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn hybrid_all_threads_config() -> chronon::UnwinderConfig {
    chronon::UnwinderConfig {
        profiling: chronon::ProfilingConfig {
            mode: chronon::ProfilingMode::All,
            ..Default::default()
        },
        native: chronon::NativeUnwindConfig {
            enabled: true,
            include_native_threads: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn hybrid_config() -> chronon::UnwinderConfig {
    chronon::UnwinderConfig {
        native: chronon::NativeUnwindConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn numba_is_available() -> bool {
    std::process::Command::new(python_path())
        .args(["-c", "import numba"])
        .output()
        .is_ok_and(|output| output.status.success())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Copy)]
struct ExpectedHybridFrame {
    function: &'static str,
    is_native: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const EXPECTED_RUST_HYBRID_STACK: &[ExpectedHybridFrame] = &[
    ExpectedHybridFrame {
        function: "rust_leaf",
        is_native: true,
    },
    ExpectedHybridFrame {
        function: "py_callback",
        is_native: false,
    },
    ExpectedHybridFrame {
        function: "rust_middle",
        is_native: true,
    },
    ExpectedHybridFrame {
        function: "rust_entry",
        is_native: true,
    },
    ExpectedHybridFrame {
        function: "<module>",
        is_native: false,
    },
];

#[cfg(any(target_os = "linux", target_os = "macos"))]
const EXPECTED_RUST_MIXED_THREAD_STACK: &[ExpectedHybridFrame] = &[
    ExpectedHybridFrame {
        function: "rust_leaf",
        is_native: true,
    },
    ExpectedHybridFrame {
        function: "py_callback",
        is_native: false,
    },
    ExpectedHybridFrame {
        function: "rust_middle",
        is_native: true,
    },
    ExpectedHybridFrame {
        function: "rust_entry",
        is_native: true,
    },
];

#[cfg(any(target_os = "linux", target_os = "macos"))]
const RUST_HYBRID_SOURCE_SUFFIX: &str = "tests/fixtures/rust_hybrid_ctypes/lib.rs";

// These assertion helpers are also defined in tests/integration/api.rs (for `Frame`)
// and python/tests/test_integration_recording.py (for `FrameSnapshot`).
// Keep in sync when modifying expected frame data or assertion logic.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn extract_expected_hybrid_subsequence(
    frames: &FrameList,
    expected: &[ExpectedHybridFrame],
) -> Option<FrameList> {
    let mut matched = Vec::with_capacity(expected.len());
    let mut next = 0;

    for frame in frames.iter_all() {
        let expected_frame = expected.get(next)?;
        if frame.func_name() == expected_frame.function
            && frame.is_native() == expected_frame.is_native
        {
            matched.push(match frame {
                FrameRef::Python(frame) => HybridFrame::Python(frame.clone()),
                FrameRef::Native(frame) => HybridFrame::Native(frame.clone()),
            });
            next += 1;
            if next == expected.len() {
                return Some(FrameList::from_hybrid(matched));
            }
        }
    }

    None
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn find_rust_hybrid_frames(
    traces: &[InterpreterResult],
    expected: &[ExpectedHybridFrame],
) -> Option<FrameList> {
    traces
        .iter()
        .flat_map(|interp| &interp.threads)
        .find_map(|thread| extract_expected_hybrid_subsequence(&thread.stack, expected))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn find_rust_module_thread(
    traces: &[InterpreterResult],
    script_path: &Path,
    module_line: u32,
) -> Option<FrameList> {
    let expected_path = script_path.to_string_lossy();
    traces
        .iter()
        .flat_map(|interp| &interp.threads)
        .find_map(|thread| {
            thread
                .stack
                .iter_all()
                .any(|frame| {
                    matches!(frame, FrameRef::Python(_))
                        && frame.func_name() == "<module>"
                        && frame.as_python().is_some_and(|py| {
                            py.file_name.as_ref() == expected_path.as_ref()
                                && py.location.lineno == module_line as i32
                        })
                })
                .then(|| thread.stack.clone())
        })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn find_native_thread_with_frame<'a>(
    traces: &'a [InterpreterResult],
    function: &str,
) -> Option<&'a ThreadInfo> {
    traces
        .iter()
        .flat_map(|interp| &interp.threads)
        .find(|thread| {
            let has_anchor = thread
                .stack
                .iter_all()
                .any(|frame| frame.is_native() && frame.func_name() == function);
            let has_python = thread
                .stack
                .iter_all()
                .any(|frame| matches!(frame, FrameRef::Python(_)));
            has_anchor && !has_python
        })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_native_frame_metadata(
    frame: &FrameRef<'_>,
    library_file_name: &str,
    line_range: LineRange,
) {
    let FrameRef::Native(native) = frame else {
        panic!("native frame");
    };
    let symbol = native.symbol().expect("symbolized native frame");
    assert_eq!(symbol.name.as_ref(), frame.func_name());
    assert!(native.pc > 0, "Expected native PC to be non-zero");
    assert!(
        !native.is_python_runtime && !symbol.is_python_runtime,
        "Expected Rust fixture frame {} to be retained",
        symbol.name,
    );
    assert!(
        !symbol.module().is_empty() && !symbol.module().contains("<unknown>"),
        "Expected native module path, got {}",
        symbol.module(),
    );
    assert!(
        symbol.module().ends_with(library_file_name),
        "Expected native module path to end with {library_file_name}, got {}",
        symbol.module(),
    );
    assert!(
        symbol
            .file()
            .is_some_and(|file| !file.is_empty() && file.ends_with(RUST_HYBRID_SOURCE_SUFFIX)),
        "Expected native frame {} to point at {}, got {:?}",
        symbol.name,
        RUST_HYBRID_SOURCE_SUFFIX,
        symbol.file(),
    );

    let line = symbol.line().unwrap_or_else(|| {
        panic!(
            "Expected native frame {} to have a line number",
            symbol.name
        )
    });
    assert!(
        line_range.contains(line),
        "Expected native frame {} line {} to be within {}..={}",
        symbol.name,
        line,
        line_range.start,
        line_range.end,
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_python_frame_metadata(
    frame: &FrameRef<'_>,
    function: &str,
    script_path: &Path,
    line: u32,
) {
    let python = frame.as_python().expect("python frame");
    let expected_path = script_path.to_string_lossy();
    let expected_basename_start = expected_path.rfind('/').map_or(0, |index| index + 1);

    assert_eq!(python.func_name.as_ref(), function);
    assert_eq!(python.file_name.as_ref(), expected_path.as_ref());
    assert_eq!(python.location.lineno, line as i32);
    assert_eq!(python.basename_start(), expected_basename_start);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_rust_hybrid_anchor_frames(fixture: &PythonRustHybridFixture, stack: &FrameList) {
    let frames: Vec<_> = stack.iter_all().collect();
    let markers = fixture.source_markers();
    assert_eq!(frames.len(), EXPECTED_RUST_HYBRID_STACK.len());
    assert_eq!(
        frames
            .iter()
            .map(|frame| frame.func_name())
            .collect::<Vec<_>>(),
        EXPECTED_RUST_HYBRID_STACK
            .iter()
            .map(|frame| frame.function)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        frames
            .iter()
            .map(|frame| frame.is_native())
            .collect::<Vec<_>>(),
        EXPECTED_RUST_HYBRID_STACK
            .iter()
            .map(|frame| frame.is_native)
            .collect::<Vec<_>>()
    );

    assert_native_frame_metadata(
        &frames[0],
        fixture.library_file_name(),
        markers.rust_leaf_line_range,
    );
    assert_python_frame_metadata(
        &frames[1],
        "py_callback",
        fixture.script_path(),
        fixture.py_callback_line(),
    );
    assert_native_frame_metadata(
        &frames[2],
        fixture.library_file_name(),
        LineRange {
            start: markers.rust_middle_line.saturating_sub(1),
            end: markers.rust_middle_line,
        },
    );
    assert_native_frame_metadata(
        &frames[3],
        fixture.library_file_name(),
        LineRange {
            start: markers.rust_entry_line.saturating_sub(1),
            end: markers.rust_entry_line,
        },
    );
    assert_python_frame_metadata(
        &frames[4],
        "<module>",
        fixture.script_path(),
        fixture
            .module_line()
            .expect("single-thread fixture should have module line"),
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_rust_mixed_thread_hybrid_frames(fixture: &PythonRustHybridFixture, stack: &FrameList) {
    let frames: Vec<_> = stack.iter_all().collect();
    let markers = fixture.source_markers();
    assert_eq!(frames.len(), EXPECTED_RUST_MIXED_THREAD_STACK.len());
    assert_eq!(
        frames
            .iter()
            .map(|frame| frame.func_name())
            .collect::<Vec<_>>(),
        EXPECTED_RUST_MIXED_THREAD_STACK
            .iter()
            .map(|frame| frame.function)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        frames
            .iter()
            .map(|frame| frame.is_native())
            .collect::<Vec<_>>(),
        EXPECTED_RUST_MIXED_THREAD_STACK
            .iter()
            .map(|frame| frame.is_native)
            .collect::<Vec<_>>()
    );

    assert_native_frame_metadata(
        &frames[0],
        fixture.library_file_name(),
        markers.rust_leaf_line_range,
    );
    assert_python_frame_metadata(
        &frames[1],
        "py_callback",
        fixture.script_path(),
        fixture.py_callback_line(),
    );
    assert_native_frame_metadata(
        &frames[2],
        fixture.library_file_name(),
        LineRange {
            start: markers.rust_middle_line.saturating_sub(1),
            end: markers.rust_middle_line,
        },
    );
    assert_native_frame_metadata(
        &frames[3],
        fixture.library_file_name(),
        LineRange {
            start: markers.rust_entry_line.saturating_sub(1),
            end: markers.rust_entry_line,
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_rust_mixed_main_thread(fixture: &PythonRustHybridFixture, stack: &FrameList) {
    let frames: Vec<_> = stack.iter_all().collect();
    let module_line = fixture
        .module_line()
        .expect("mixed-thread fixture should have module line");
    let module_frame = frames
        .iter()
        .find(|frame| {
            frame.func_name() == "<module>"
                && frame.as_python().is_some_and(|python| {
                    u32::try_from(python.location.lineno).ok() == Some(module_line)
                })
        })
        .expect("Expected mixed-thread main thread to include <module>");

    assert_python_frame_metadata(module_frame, "<module>", fixture.script_path(), module_line);
    assert!(
        frames.iter().all(|frame| {
            !matches!(
                frame.func_name(),
                "rust_leaf" | "rust_middle" | "rust_entry" | "py_callback"
            )
        }),
        "Main Python thread should not contain Rust hybrid worker anchors: {:?}",
        frames
            .iter()
            .map(|frame| frame.func_name())
            .collect::<Vec<_>>(),
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_rust_mixed_native_only_thread(fixture: &PythonRustHybridFixture, stack: &FrameList) {
    let frames: Vec<_> = stack.iter_all().collect();
    let native_leaf = frames
        .iter()
        .find(|frame| frame.is_native() && frame.func_name() == "rust_native_leaf")
        .expect("Expected mixed-thread core sample to include rust_native_leaf");

    assert_native_frame_metadata(
        native_leaf,
        fixture.library_file_name(),
        fixture.source_markers().rust_native_leaf_line_range,
    );
    assert!(
        frames
            .iter()
            .all(|frame| !matches!(frame, FrameRef::Python(_))),
        "Native-only worker thread should not contain Python frames: {:?}",
        frames
            .iter()
            .map(|frame| frame.func_name())
            .collect::<Vec<_>>(),
    );
}

#[cfg(target_os = "linux")]
struct GeneratedCoreFile {
    path: PathBuf,
    stdout: String,
    stderr: String,
}

#[cfg(target_os = "linux")]
fn run_gcore(pid: i32) -> Option<GeneratedCoreFile> {
    let core_dir = std::env::temp_dir();
    let core_path = core_dir.join(format!("core.{pid}"));

    let result = std::process::Command::new("gcore")
        .args(["-o", core_dir.join("core").to_str().unwrap()])
        .arg(pid.to_string())
        .output();

    match result {
        Ok(output) if output.status.success() => Some(GeneratedCoreFile {
            path: core_path,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }),
        Ok(output) => {
            eprintln!("gcore failed: {}", String::from_utf8_lossy(&output.stderr));
            None
        }
        Err(e) => {
            eprintln!("gcore not available: {e}");
            None
        }
    }
}

/// Generate a core file with `gcore`. Returns its path on success, or `None`
/// if `gcore` is unavailable or fails.
#[cfg(target_os = "linux")]
fn generate_core_file(pid: i32) -> Option<PathBuf> {
    run_gcore(pid).map(|core| core.path)
}

#[cfg(target_os = "linux")]
struct GcoreThreadedCoreSupport {
    supported: bool,
    gdb_version: String,
    probe_summary: String,
}

#[cfg(target_os = "linux")]
fn gdb_version_string() -> Option<String> {
    let output = std::process::Command::new("gdb")
        .arg("--version")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or("gdb (unknown version)")
            .trim()
            .to_string(),
    )
}

#[cfg(target_os = "linux")]
fn inspect_core_with_gdb(core_path: &Path) -> Option<String> {
    let output = std::process::Command::new("gdb")
        .args([
            "-q",
            "-batch",
            "-iex",
            "set auto-load safe-path /",
            "-ex",
            "thread apply all bt 20",
        ])
        .arg(python_path())
        .arg(core_path)
        .output()
        .ok()?;

    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.stderr.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    Some(text)
}

#[cfg(target_os = "linux")]
fn parse_gdb_thread_backtraces(gdb_output: &str) -> Vec<Vec<&str>> {
    let mut threads = Vec::new();
    let mut current = Vec::new();

    for line in gdb_output.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("Thread ") {
            if !current.is_empty() {
                threads.push(std::mem::take(&mut current));
            }
            current.push(trimmed);
        } else if !current.is_empty() {
            current.push(trimmed);
        }
    }

    if !current.is_empty() {
        threads.push(current);
    }

    threads
}

#[cfg(target_os = "linux")]
fn thread_contains_any(lines: &[&str], markers: &[&str]) -> bool {
    lines
        .iter()
        .any(|line| markers.iter().any(|marker| line.contains(marker)))
}

#[cfg(target_os = "linux")]
fn thread_has_ordered_markers(lines: &[&str], groups: &[&[&str]]) -> bool {
    let mut start = 0;
    for group in groups {
        let Some(relative_index) = lines[start..]
            .iter()
            .position(|line| group.iter().any(|marker| line.contains(marker)))
        else {
            return false;
        };
        start += relative_index + 1;
    }
    true
}

#[cfg(target_os = "linux")]
fn gdb_thread_has_hybrid_worker_stack(lines: &[&str]) -> bool {
    thread_has_ordered_markers(
        lines,
        &[
            &["rust_leaf"],
            &[
                "py_rust_leaf",
                "PyObject_CallNoArgs",
                "_PyEval_EvalFrameDefault",
            ],
            &["call_python_callback", "rust_middle", "rust_entry"],
        ],
    )
}

#[cfg(target_os = "linux")]
fn gdb_output_has_hybrid_worker_stack(gdb_output: &str) -> bool {
    parse_gdb_thread_backtraces(gdb_output)
        .iter()
        .any(|thread| gdb_thread_has_hybrid_worker_stack(thread))
}

#[cfg(target_os = "linux")]
fn gdb_thread_has_native_only_worker_stack(lines: &[&str]) -> bool {
    thread_has_ordered_markers(
        lines,
        &[
            &["rust_native_leaf"],
            &[
                "rust_spawn_native_thread",
                "__rust_begin_short_backtrace",
                "spawn_unchecked",
                "thread_start",
            ],
        ],
    ) && !thread_contains_any(
        lines,
        &[
            "PyObject_",
            "_PyEval_",
            "py_rust_leaf",
            "call_python_callback",
            "rust_middle",
            "rust_entry",
        ],
    )
}

#[cfg(target_os = "linux")]
fn gdb_output_has_native_only_worker_stack(gdb_output: &str) -> bool {
    parse_gdb_thread_backtraces(gdb_output)
        .iter()
        .any(|thread| gdb_thread_has_native_only_worker_stack(thread))
}

#[cfg(target_os = "linux")]
fn probe_gcore_threaded_core_support() -> Option<GcoreThreadedCoreSupport> {
    let gdb_version = gdb_version_string()?;

    // Installed gcore builds differ in how they capture large threaded stacks.
    // Use a real mixed-thread core and require both worker stack shapes.
    let (listener, port) = create_server_socket_ephemeral();
    let fixture = PythonRustHybridFixture::spawn(port, RustHybridScenario::MixedThreads);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    wait_for_signals(&mut stream, &[b"hybrid_ready", b"native_ready"]).expect("ready signals");

    let core = run_gcore(fixture.pid())?;
    let _cleanup = scopeguard::guard(core.path.clone(), |p| {
        let _ = std::fs::remove_file(p);
    });

    let gdb_output = inspect_core_with_gdb(&core.path)
        .expect("Expected gdb to inspect the mixed-thread probe core");
    let hybrid_deep = gdb_output_has_hybrid_worker_stack(&gdb_output);
    let native_deep = gdb_output_has_native_only_worker_stack(&gdb_output);
    let warned_large_chunk = core.stderr.contains("1048576 bytes at");

    let mut probe_summary = format!(
        "probe_hybrid_deep={hybrid_deep}, probe_native_deep={native_deep}, gcore_warned_1mb={warned_large_chunk}"
    );
    let gcore_stderr_hint = core
        .stderr
        .lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                && (line.contains("Memory read failed for corefile section")
                    || line.contains("1048576 bytes at"))
        })
        .or_else(|| {
            core.stderr
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
        });
    if let Some(line) = gcore_stderr_hint {
        probe_summary.push_str(", gcore_stderr=");
        probe_summary.push_str(line);
    }
    let gcore_stdout_hint = core
        .stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && line.contains("Saved corefile"))
        .or_else(|| {
            core.stdout
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
        });
    if let Some(line) = gcore_stdout_hint {
        probe_summary.push_str(", gcore_stdout=");
        probe_summary.push_str(line);
    }
    let gdb_hint = gdb_output
        .lines()
        .find(|line| {
            line.contains("rust_middle")
                || line.contains("call_python_callback")
                || line.contains("rust_native_leaf")
                || line.contains("0x0000000000000000")
        })
        .map(str::trim)
        .unwrap_or("no useful gdb stack markers found");
    probe_summary.push_str(", gdb_hint=");
    probe_summary.push_str(gdb_hint);

    Some(GcoreThreadedCoreSupport {
        supported: hybrid_deep && native_deep,
        gdb_version,
        probe_summary,
    })
}

/// Returns `None` if gcore/gdb is not installed.
/// Returns `Some(support)` where `support.supported` indicates whether the
/// installed gcore can produce valid threaded core dumps.
#[cfg(target_os = "linux")]
fn gcore_supports_threaded_cores() -> Option<&'static GcoreThreadedCoreSupport> {
    static SUPPORT: OnceLock<Option<GcoreThreadedCoreSupport>> = OnceLock::new();
    SUPPORT
        .get_or_init(probe_gcore_threaded_core_support)
        .as_ref()
}

/// Test native unwinding with a simple 4-deep call stack using functools.partial.
#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn test_native_unwinding_single_thread() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = native_scripts::SINGLE_THREAD.replace("{port}", &port.to_string());
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    wait_for_signal(&mut stream, b"ready").expect("ready signal");
    let unwinder = retry_with_backoff(MAX_TRIES, || {
        chronon::HybridUnwinder::attach_with_config(fixture.pid(), hybrid_config())
            .map_err(|e| format!("Failed to create HybridUnwinder: {e}"))
    })
    .unwrap();
    let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).unwrap();

    // WHEN
    let result = poll_with_backoff(MAX_TRIES, || {
        let traces = unwinder.get_stack_trace().ok()?;
        for thread in traces.iter().flat_map(|i| &i.threads) {
            let funcs = get_python_funcs(thread);
            if funcs.iter().any(|s| s == "fourth_func") {
                let hybrid_funcs = get_hybrid_python_funcs(thread).expect("hybrid frames");
                let native_count = count_native_frames(thread);
                return Some((funcs, hybrid_funcs, native_count));
            }
        }
        None
    });

    // THEN
    let (funcs, hybrid_funcs, native_count) = result.expect("Failed to get expected stack trace");
    assert_eq!(
        funcs,
        vec![
            "fourth_func",
            "third_func",
            "second_func",
            "first_func",
            "<module>"
        ]
    );
    assert!(hybrid_funcs.iter().any(|s| s == "fourth_func"));
    assert!(hybrid_funcs.iter().any(|s| s == "first_func"));
    assert!(native_count > 0, "should have native frames");
    eprintln!(
        "Single thread: {} Python, {} Native",
        hybrid_funcs.len(),
        native_count
    );
}

#[test]
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn test_native_unwinding_through_numba_jit() {
    if !numba_is_available() {
        eprintln!("Skipping Numba JIT test: numba is not installed");
        return;
    }

    // GIVEN
    let (fixture, _stream) =
        spawn_ready_python_fixture(native_scripts::NUMBA_JIT, b"ready").expect("Numba fixture");
    let mut unwinder = chronon::HybridUnwinder::attach_with_config(fixture.pid(), hybrid_config())
        .unwrap()
        .init(chronon::ThreadSelection::AllThreads)
        .unwrap();

    // WHEN
    let matched_stack = poll_with_backoff(MAX_TRIES, || {
        unwinder
            .get_stack_trace()
            .ok()?
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .find(|thread| {
                let has_caller = thread.stack.iter_all().any(|frame| {
                    matches!(frame, FrameRef::Python(_)) && frame.func_name() == "python_caller"
                });
                let has_kernel = thread.stack.iter_all().any(|frame| {
                    frame.is_native() && frame.func_name().contains("chronon_numba_kernel")
                });
                has_caller && has_kernel
            })
            .map(|_| ())
    });

    // THEN
    matched_stack.expect("Expected a Numba JIT frame and its Python caller in one stack");
}

#[cfg(all(target_os = "linux", target_pointer_width = "64", feature = "cli"))]
fn check_numba_jit_core(mode: &str) {
    if !numba_is_available() {
        eprintln!("Skipping Numba JIT core test: numba is not installed");
        return;
    }
    let (fixture, _stream) =
        spawn_ready_python_fixture(native_scripts::NUMBA_JIT, b"ready").expect("Numba fixture");
    let Some(core_path) = generate_core_file(fixture.pid()) else {
        eprintln!("Skipping Numba JIT core test: gcore unavailable");
        return;
    };
    let core = scopeguard::guard(core_path, |path| {
        let _ = std::fs::remove_file(path);
    });
    drop(fixture);

    for method in ["auto", "rendezvous", "nt-file"] {
        let output = super::common::run_chronon(&[
            "dump",
            "--core",
            core.to_str().unwrap(),
            mode,
            "--no-source",
            "--lib-method",
            method,
        ]);
        let text = super::common::combined_output(&output);
        assert!(output.status.success(), "{mode}, {method}: {text}");
        assert!(
            text.contains("chronon_numba_kernel"),
            "{mode}, {method}: {text}"
        );
        assert!(text.contains("[jit-"), "{mode}, {method}: {text}");
        if mode == "--native" {
            assert!(text.contains("python_caller"), "{method}: {text}");
        }
    }
}

#[test]
#[cfg(all(target_os = "linux", target_pointer_width = "64", feature = "cli"))]
fn test_numba_jit_core_native_only() {
    check_numba_jit_core("--native-only");
}

#[test]
#[cfg(all(target_os = "linux", target_pointer_width = "64", feature = "cli"))]
fn test_numba_jit_core_hybrid() {
    check_numba_jit_core("--native");
}

/// Test native unwinding with 3 threads (main + 2 workers).
#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn test_native_unwinding_multiple_threads() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = native_scripts::MULTIPLE_THREADS.replace("{port}", &port.to_string());
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    wait_for_signal(&mut stream, b"ready").expect("ready signal");
    let unwinder = retry_with_backoff(MAX_TRIES, || {
        chronon::HybridUnwinder::attach_with_config(fixture.pid(), hybrid_config())
            .map_err(|e| format!("Failed to create HybridUnwinder: {e}"))
    })
    .unwrap();
    let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).unwrap();

    // WHEN
    let result = poll_with_backoff(MAX_TRIES, || {
        let traces = unwinder.get_stack_trace().ok()?;
        let mut main_ok = false;
        let mut workers_ok = 0;

        for thread in traces.iter().flat_map(|i| &i.threads) {
            let funcs = get_python_funcs(thread);

            // Main thread
            if funcs.iter().any(|s| s == "third_func") && funcs.iter().any(|s| s == "first_func") {
                let hybrid_funcs = get_hybrid_python_funcs(thread).expect("main hybrid");
                assert!(hybrid_funcs.iter().any(|s| s == "first_func"));
                assert!(count_native_frames(thread) > 0);
                main_ok = true;
            }

            // Worker threads
            if funcs.iter().any(|s| s == "thread_func_3") {
                let hybrid_funcs = get_hybrid_python_funcs(thread).expect("worker hybrid");
                assert!(hybrid_funcs.iter().any(|s| s == "thread_func_1"));
                assert!(count_native_frames(thread) > 0);
                workers_ok += 1;
            }
        }

        if main_ok && workers_ok >= 2 {
            Some(workers_ok)
        } else {
            None
        }
    });

    // THEN
    let workers_ok = result.expect("Failed to find all 3 threads");
    eprintln!("Found main + {workers_ok} workers with hybrid frames");
}

/// Test native unwinding through a real Python -> Rust -> Python -> Rust hybrid stack.
#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn test_native_unwinding_python_rust_interleaving() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let fixture = PythonRustHybridFixture::spawn(port, RustHybridScenario::SingleThread);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    wait_for_signal(&mut stream, b"ready").expect("ready signal");

    let unwinder = retry_with_backoff(MAX_TRIES, || {
        chronon::HybridUnwinder::attach_with_config(fixture.pid(), hybrid_config())
            .map_err(|e| format!("Failed to create HybridUnwinder: {e}"))
    })
    .unwrap();
    let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).unwrap();

    // WHEN
    let matched_frames = poll_with_backoff(MAX_TRIES, || {
        let traces = unwinder.get_stack_trace().ok()?;
        find_rust_hybrid_frames(&traces, EXPECTED_RUST_HYBRID_STACK)
    })
    .expect("Failed to get expected Python/Rust hybrid stack");

    // THEN
    assert_rust_hybrid_anchor_frames(&fixture, &matched_frames);
}

/// Test native unwinding through mixed Rust-spawned hybrid and native-only worker threads.
#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn test_native_unwinding_python_rust_mixed_threads() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let fixture = PythonRustHybridFixture::spawn(port, RustHybridScenario::MixedThreads);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    wait_for_signals(&mut stream, &[b"hybrid_ready", b"native_ready"]).expect("ready signals");

    let mut config = hybrid_all_threads_config();
    if cfg!(target_os = "linux") {
        config.profiling.capture_syscalls = true;
    }
    let unwinder = retry_with_backoff(MAX_TRIES, || {
        chronon::HybridUnwinder::attach_with_config(fixture.pid(), config)
            .map_err(|e| format!("Failed to create HybridUnwinder: {e}"))
    })
    .unwrap();
    let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).unwrap();

    // WHEN
    let module_line = fixture
        .module_line()
        .expect("mixed-thread fixture should have module line");
    let (hybrid_frames, main_thread_frames, native_only_thread_frames) =
        poll_with_backoff(MAX_TRIES, || {
            let traces = unwinder.get_stack_trace().ok()?;
            let hybrid_frames = find_rust_hybrid_frames(&traces, EXPECTED_RUST_MIXED_THREAD_STACK)?;
            let main_thread_frames =
                find_rust_module_thread(&traces, fixture.script_path(), module_line)?;
            let native_only_thread = find_native_thread_with_frame(&traces, "rust_native_leaf")?;
            #[cfg(target_os = "linux")]
            {
                let active_syscall = traces
                    .iter()
                    .flat_map(|trace| &trace.threads)
                    .find(|thread| {
                        thread
                            .stack
                            .iter_all()
                            .any(|frame| frame.func_name() == "rust_leaf")
                    })
                    .and_then(|thread| thread.syscall.as_ref())
                    .map(|syscall| syscall.capture);
                if active_syscall != Some(chronon_process::syscall::SyscallCapture::Running) {
                    return None;
                }
                if !matches!(
                    native_only_thread
                        .syscall
                        .as_ref()
                        .map(|syscall| syscall.capture),
                    Some(chronon_process::syscall::SyscallCapture::Blocked(_))
                ) {
                    return None;
                }
            }
            Some((
                hybrid_frames,
                main_thread_frames,
                native_only_thread.stack.clone(),
            ))
        })
        .expect("Failed to get expected mixed Python/Rust thread shapes");

    // THEN
    assert_rust_mixed_thread_hybrid_frames(&fixture, &hybrid_frames);
    assert_rust_mixed_main_thread(&fixture, &main_thread_frames);
    assert_rust_mixed_native_only_thread(&fixture, &native_only_thread_frames);
}

/// Test core file analysis without native unwinding.
#[test]
#[cfg(target_os = "linux")]
fn test_core_file_analysis() {
    use chronon::{LibDiscoveryMethod, PythonUnwinder};

    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = native_scripts::SINGLE_THREAD.replace("{port}", &port.to_string());
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    wait_for_signal(&mut stream, b"ready").expect("ready signal");
    let Some(core_path) = generate_core_file(fixture.pid()) else {
        eprintln!("Skipping test_core_file_analysis: gcore not available");
        return;
    };
    let _cleanup = scopeguard::guard(core_path.clone(), |p| {
        let _ = std::fs::remove_file(p);
    });
    let unwinder = PythonUnwinder::from_core_file_with_config(
        &core_path,
        LibDiscoveryMethod::Auto,
        chronon::UnwinderConfig::default(),
    )
    .unwrap();
    let mut unwinder = unwinder.init(chronon::ThreadSelection::MainThread).unwrap();

    // WHEN
    let traces = unwinder.get_stack_trace().unwrap();

    // THEN
    let found = traces.iter().flat_map(|i| &i.threads).any(|thread| {
        let funcs = get_python_funcs(thread);
        funcs.iter().any(|s| s == "fourth_func")
            && funcs
                == vec![
                    "fourth_func",
                    "third_func",
                    "second_func",
                    "first_func",
                    "<module>",
                ]
    });
    assert!(found, "Should find expected stack in core file");
    eprintln!("Core file analysis (no native): OK");
}

/// Test core file analysis WITH native unwinding (hybrid Python + C frames).
///
/// Verifies that the native core-file constructor produces hybrid stacks
/// containing both Python frames and native C frames from the interpreter.
#[test]
#[cfg(target_os = "linux")]
fn test_core_file_native_unwinding() {
    use chronon::{CoreFileUnwinder, LibDiscoveryMethod};

    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = native_scripts::SINGLE_THREAD.replace("{port}", &port.to_string());
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    wait_for_signal(&mut stream, b"ready").expect("ready signal");
    let Some(core_path) = generate_core_file(fixture.pid()) else {
        eprintln!("Skipping test_core_file_native_unwinding: gcore not available");
        return;
    };
    let _cleanup = scopeguard::guard(core_path.clone(), |p| {
        let _ = std::fs::remove_file(p);
    });

    let unwinder = CoreFileUnwinder::from_core_file_with_config(
        &core_path,
        LibDiscoveryMethod::Auto,
        hybrid_all_threads_config(),
    )
    .unwrap();
    let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).unwrap();

    // Core mappings remain fixed after the live-process refresh interval expires.
    std::thread::sleep(std::time::Duration::from_millis(1100));

    // WHEN
    let traces = unwinder.get_stack_trace().unwrap();

    // THEN - find a thread with the expected Python call stack
    let thread = traces
        .iter()
        .flat_map(|i| &i.threads)
        .find(|t| get_hybrid_python_funcs(t).is_some_and(|f| f.iter().any(|s| s == "fourth_func")))
        .expect("Should find thread with fourth_func in core file");

    // Verify Python frames are present and in the right order
    let python_funcs = get_hybrid_python_funcs(thread).unwrap();
    assert!(python_funcs.iter().any(|s| s == "fourth_func"));
    assert!(python_funcs.iter().any(|s| s == "first_func"));

    // Verify native frames are present in the hybrid stack
    let native_count = count_native_frames(thread);
    assert!(
        native_count > 0,
        "Core file hybrid stack should contain native frames"
    );

    eprintln!(
        "Core file native: {} Python, {} native frames",
        python_funcs.len(),
        native_count,
    );
}

/// Test core-file hybrid unwinding through a real Python -> Rust -> Python -> Rust stack.
#[test]
#[cfg(target_os = "linux")]
fn test_core_file_native_unwinding_python_rust_interleaving() {
    use chronon::{CoreFileUnwinder, LibDiscoveryMethod};

    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let fixture = PythonRustHybridFixture::spawn(port, RustHybridScenario::SingleThread);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    wait_for_signal(&mut stream, b"ready").expect("ready signal");
    let Some(core_path) = generate_core_file(fixture.pid()) else {
        eprintln!("Skipping test_core_file_native_unwinding_python_rust_interleaving: gcore not available");
        return;
    };
    let _cleanup = scopeguard::guard(core_path.clone(), |p| {
        let _ = std::fs::remove_file(p);
    });

    let unwinder = CoreFileUnwinder::from_core_file_with_config(
        &core_path,
        LibDiscoveryMethod::Auto,
        hybrid_all_threads_config(),
    )
    .unwrap();
    let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).unwrap();

    // WHEN
    let traces = unwinder.get_stack_trace().unwrap();
    let matched_frames = find_rust_hybrid_frames(&traces, EXPECTED_RUST_HYBRID_STACK)
        .expect("Expected Python/Rust hybrid frame order not found in core");

    // THEN
    assert_rust_hybrid_anchor_frames(&fixture, &matched_frames);
}

/// Some host `gcore` builds corrupt mixed-thread core dumps by zero-filling
/// large anonymous stack chunks after hitting embedded guard pages. That is
/// tracked upstream in gdb/33855 and fixed by c1da013915e9 ("gcore: Handle
/// unreadable pages within readable memory regions"). We do not rely on distro
/// versions here: this test first generates a mixed-thread probe core and uses
/// `gdb` to verify that both worker stacks survive intact. If the host `gcore`
/// demonstrably corrupts threaded cores, we skip this contract test rather than
/// report a false Chronon failure.
#[test]
#[cfg(target_os = "linux")]
fn test_core_file_native_unwinding_python_rust_mixed_threads() {
    use chronon::{CoreFileUnwinder, LibDiscoveryMethod};

    let Some(gcore_support) = gcore_supports_threaded_cores() else {
        eprintln!(
            "Skipping test_core_file_native_unwinding_python_rust_mixed_threads: gcore/gdb not available"
        );
        return;
    };
    if !gcore_support.supported {
        eprintln!(
            "Skipping test_core_file_native_unwinding_python_rust_mixed_threads: threaded gcore probe failed for {} ({})",
            gcore_support.gdb_version, gcore_support.probe_summary
        );
        return;
    }

    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let fixture = PythonRustHybridFixture::spawn(port, RustHybridScenario::MixedThreads);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    wait_for_signals(&mut stream, &[b"hybrid_ready", b"native_ready"]).expect("ready signals");
    let Some(core_path) = generate_core_file(fixture.pid()) else {
        eprintln!("Skipping test_core_file_native_unwinding_python_rust_mixed_threads: gcore not available");
        return;
    };
    let _cleanup = scopeguard::guard(core_path.clone(), |p| {
        let _ = std::fs::remove_file(p);
    });

    let unwinder = CoreFileUnwinder::from_core_file_with_config(
        &core_path,
        LibDiscoveryMethod::Auto,
        hybrid_all_threads_config(),
    )
    .unwrap();
    let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).unwrap();

    // WHEN
    let traces = unwinder.get_stack_trace().unwrap();

    // THEN
    let hybrid_frames = find_rust_hybrid_frames(&traces, EXPECTED_RUST_MIXED_THREAD_STACK)
        .expect("Expected Python/Rust mixed-worker frame order not found in core");
    let module_line = fixture
        .module_line()
        .expect("mixed-thread fixture should have module line");
    let main_thread_frames = find_rust_module_thread(&traces, fixture.script_path(), module_line)
        .expect("Expected main Python thread in mixed-thread core sample");
    let native_only_thread = find_native_thread_with_frame(&traces, "rust_native_leaf")
        .expect("Expected native-only Rust worker thread in mixed-thread core sample");

    assert_rust_mixed_thread_hybrid_frames(&fixture, &hybrid_frames);
    assert_rust_mixed_main_thread(&fixture, &main_thread_frames);
    assert_rust_mixed_native_only_thread(&fixture, &native_only_thread.stack);
}

/// Discover which on-disk file backs the Python runtime by spawning `python`
/// and reading its `/proc/self/maps`. Returns the canonical path of the mapped
/// libpython if shared, otherwise the canonical path of the executable
/// (statically-linked builds). Cached: each test binary invocation pays the
/// subprocess cost at most once.
///
/// Ground truth is the live mapping, not `sysconfig`. Some interpreters set
/// `Py_ENABLE_SHARED=1` yet do not actually have libpython mapped at runtime.
#[cfg(target_os = "linux")]
fn discover_python_runtime_file() -> Option<&'static Path> {
    static RUNTIME_FILE: OnceLock<Option<PathBuf>> = OnceLock::new();
    RUNTIME_FILE
        .get_or_init(|| {
            let python = python_path();
            let output = std::process::Command::new(&python)
                .args([
                    "-c",
                    r"
import os
mapped = None
with open('/proc/self/maps') as f:
    for line in f:
        parts = line.split(maxsplit=5)
        if len(parts) < 6:
            continue
        path = parts[5]
        if 'libpython' in path.rsplit('/', 1)[-1]:
            mapped = path
            break
if mapped is None:
    mapped = os.readlink('/proc/self/exe')
print(os.path.realpath(mapped))
",
                ])
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if path.is_empty() {
                None
            } else {
                Some(PathBuf::from(path))
            }
        })
        .as_deref()
}

/// Spawn a Python subprocess from a temp copy of the interpreter, have it
/// unlink the on-disk file backing its own runtime (libpython if shared, or
/// the executable itself for statically-linked builds), then signal ready.
///
/// After this returns, the target process is alive with its Python runtime
/// mapped but the on-disk file gone. This is the same state chronon must
/// handle for mid-deploy services, dlopen'd temp libraries, and post-mortem
/// forensics.
#[cfg(target_os = "linux")]
struct DeletedRuntimePythonFixture {
    child: std::process::Child,
    pid: i32,
    _temp_dir: tempfile::TempDir,
    to_unlink: PathBuf,
}

#[cfg(target_os = "linux")]
impl DeletedRuntimePythonFixture {
    fn spawn(port: u16) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt;

        let runtime_src = discover_python_runtime_file()?;
        let exe_src = std::fs::canonicalize(PathBuf::from(python_path())).ok()?;
        let libpython_was_shared = runtime_src != exe_src;

        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");

        let exe_dst = temp_dir
            .path()
            .join(exe_src.file_name().expect("python path has a file name"));
        std::fs::copy(&exe_src, &exe_dst).expect("Failed to copy python executable");
        let mut perms = std::fs::metadata(&exe_dst)
            .expect("metadata on copied python")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&exe_dst, perms).expect("chmod copied python");

        let to_unlink = if libpython_was_shared {
            let lib_dst = temp_dir
                .path()
                .join(runtime_src.file_name().expect("libpython has a file name"));
            std::fs::copy(runtime_src, &lib_dst).expect("Failed to copy libpython");
            lib_dst
        } else {
            exe_dst.clone()
        };

        // Connect FIRST, signal `starting`, then unlink, then signal `ready`.
        // This lets the test layer distinguish "couldn't bring up python" from
        // "couldn't unlink the runtime file" without parsing stderr. The path
        // comes via env var to avoid Rust→Python string-escaping mismatches
        // (Debug emits `\u{XXXX}` for non-ASCII tempdirs, which Python rejects).
        let script = format!(
            r#"
import os, socket, functools, time

UNLINK_PATH = os.environ["CHRONON_TEST_UNLINK_PATH"]

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b"starting\n")

os.unlink(UNLINK_PATH)
assert not os.path.exists(UNLINK_PATH), "unlink did not remove file"

def first_func():
    second_func()

def second_func():
    third_func()

def third_func():
    p = functools.partial(fourth_func)
    p()

def fourth_func():
    sock.sendall(b"ready\n")
    time.sleep(1000)

first_func()
"#,
        );

        let script_path = temp_dir.path().join("deleted_runtime_script.py");
        std::fs::write(&script_path, script).expect("Failed to write script");

        let mut command = std::process::Command::new(&exe_dst);
        command
            .arg(&script_path)
            .env("CHRONON_TEST_UNLINK_PATH", &to_unlink)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if libpython_was_shared {
            // Prepend, not replace: the parent test runner may set
            // `LD_LIBRARY_PATH` so libpython can resolve its own DT_NEEDED
            // dependencies (e.g. custom OpenSSL/libffi in sandboxed CI).
            // Overwriting would silently break python bootstrap.
            let inherited = std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
            let mut combined = std::ffi::OsString::from(temp_dir.path());
            if !inherited.is_empty() {
                combined.push(":");
                combined.push(&inherited);
            }
            command.env("LD_LIBRARY_PATH", combined);
        }

        let mut child = command.spawn().ok()?;
        let pid = child.id() as i32;

        // Tiny liveness probe; matches PythonFixture::spawn_script_named.
        // A slow bootstrap still gets caught by accept_with_timeout later.
        std::thread::sleep(std::time::Duration::from_millis(100));
        if let Ok(Some(status)) = child.try_wait() {
            let output = child.wait_with_output().ok()?;
            eprintln!(
                "Deleted-runtime python exited early ({status})\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return None;
        }

        Some(Self {
            child,
            pid,
            _temp_dir: temp_dir,
            to_unlink,
        })
    }

    fn pid(&self) -> i32 {
        self.pid
    }

    /// Path the target process was instructed to unlink.
    fn unlinked_path(&self) -> &Path {
        &self.to_unlink
    }

    fn dump_output(&mut self) {
        use std::io::Read;
        let mut out = Vec::new();
        if let Some(mut stdout) = self.child.stdout.take() {
            let _ = stdout.read_to_end(&mut out);
        }
        let mut err = Vec::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = stderr.read_to_end(&mut err);
        }
        if !out.is_empty() {
            eprintln!(
                "Deleted-runtime python stdout (pid {}):\n{}",
                self.pid,
                String::from_utf8_lossy(&out)
            );
        }
        if !err.is_empty() {
            eprintln!(
                "Deleted-runtime python stderr (pid {}):\n{}",
                self.pid,
                String::from_utf8_lossy(&err)
            );
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for DeletedRuntimePythonFixture {
    fn drop(&mut self) {
        let panicking = std::thread::panicking();
        // SAFETY: pid belongs to the child owned by this fixture.
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
        }
        let _ = self.child.wait();
        if panicking {
            self.dump_output();
        }
    }
}

/// Exercise the recovery paths added for deleted shared objects: parse the
/// ELF header back out of process memory for `.eh_frame` (native unwinding),
/// recover the build ID from `PT_NOTE` for symbol lookup, and (when libpython
/// itself is gone) scan the writable mapping for the `b"xdebugpy"` cookie to
/// locate `_PyRuntime`. All three fire when the file backing the Python
/// runtime is unlinked while still mapped.
#[test]
#[cfg(target_os = "linux")]
fn test_native_unwinding_deleted_python_runtime() {
    // GIVEN: python running with its own runtime file deleted from disk.
    let (listener, port) = create_server_socket_ephemeral();
    let Some(fixture) = DeletedRuntimePythonFixture::spawn(port) else {
        eprintln!(
            "Skipping test_native_unwinding_deleted_python_runtime: \
             could not spawn python from a temp copy (likely rpath or PYTHONHOME issue)"
        );
        return;
    };

    let mut stream = accept_with_timeout(&listener).expect("accept");
    // "starting" arrives before the unlink: a failure between here and "ready"
    // points squarely at the unlink itself, not python bootstrap or the socket.
    wait_for_signals(&mut stream, &[b"starting\n", b"ready\n"]).expect("starting + ready signals");

    // Precondition: the file the script unlinked must actually be gone from
    // the running process's view (shows up as `(deleted)` in /proc/PID/maps).
    // Anchor on the FULL tempdir path, not just the basename. A bare
    // `libpython3.13.so.1.0` could collide with an unrelated deleted mapping
    // and silently pass against the wrong code path. Without this check, an
    // environment where the loader resolves libpython via DT_RPATH instead of
    // LD_LIBRARY_PATH would map the original file and the recovery paths
    // under test would never fire.
    let maps = std::fs::read_to_string(format!("/proc/{}/maps", fixture.pid()))
        .expect("read target /proc/PID/maps");
    let unlink_path = fixture
        .unlinked_path()
        .to_str()
        .expect("unlink path is valid UTF-8");
    assert!(
        maps.lines()
            .any(|line| line.contains(unlink_path) && line.contains("(deleted)")),
        "Expected a mapping of {unlink_path} marked `(deleted)` in /proc/{}/maps; \
         the recovery paths under test only fire for deleted-but-mapped files. Maps:\n{maps}",
        fixture.pid(),
    );

    let unwinder = retry_with_backoff(MAX_TRIES, || {
        chronon::HybridUnwinder::attach_with_config(fixture.pid(), hybrid_config())
            .map_err(|e| format!("Failed to attach to python with deleted runtime file: {e}"))
    })
    .expect("attach should succeed against a deleted-but-mapped Python runtime");
    let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).unwrap();

    // WHEN: walk the stack.
    let result = poll_with_backoff(MAX_TRIES, || {
        let traces = unwinder.get_stack_trace().ok()?;
        for thread in traces.iter().flat_map(|i| &i.threads) {
            let funcs = get_python_funcs(thread);
            if funcs.iter().any(|s| s == "fourth_func") {
                let native_count = count_native_frames(thread);
                let native_funcs: Vec<String> = thread
                    .stack
                    .iter_all()
                    .filter(FrameRef::is_native)
                    .map(|f| f.func_name().to_string())
                    .collect();
                return Some((funcs, native_count, native_funcs));
            }
        }
        None
    });

    // THEN: Python detection survives a deleted runtime file (cookie scan when
    // libpython is gone, or fresh ELF parse from mapped memory for the deleted
    // executable). The Python stack is fully reconstructed (unwinding from
    // PT_GNU_EH_FRAME in mapped memory). Native frames carry real symbol names
    // for exported libpython functions, recovered via the build ID + .dynsym
    // path rather than the `<0x{pc:x}>` raw-address fallback that chronon-unwind
    // emits when a symbol cannot be resolved.
    let (funcs, native_count, native_funcs) =
        result.expect("Failed to recover stack from deleted-runtime python");
    assert_eq!(
        funcs,
        vec![
            "fourth_func",
            "third_func",
            "second_func",
            "first_func",
            "<module>",
        ],
        "Python frames must be intact when the runtime file is deleted",
    );
    assert!(
        native_count > 0,
        "Native unwinding through a deleted runtime should still produce frames",
    );
    // Count exported libpython symbols positively. The trace through the
    // interpreter (first_func to fourth_func plus module entry) routinely
    // recovers Py_BytesMain, Py_RunMain, PyEval_EvalCode, PyObject_Vectorcall
    // and friends via .dynsym. A floor of 3 catches a regression that loses
    // all but a stray symbol while leaving room for normal variation across
    // CPython builds. The remaining frames legitimately come back as
    // `<0x{pc:x}>` for static functions absent from .dynsym (see
    // chronon-unwind/src/stack.rs map_or_else default).
    let libpython_symbols = native_funcs
        .iter()
        .filter(|n| n.starts_with("Py") || n.starts_with("_Py"))
        .count();
    assert!(
        libpython_symbols >= 3,
        "Expected at least 3 libpython-exported symbols in native frames; only \
         {libpython_symbols} surfaced. Build-id-driven .dynsym recovery from the \
         deleted runtime regressed. Frames: {native_funcs:?}",
    );
}

#[test]
#[cfg(all(target_os = "linux", target_pointer_width = "64", feature = "cli"))]
fn test_numba_jit_cli_capture_modes() {
    if !numba_is_available() {
        eprintln!("Skipping Numba JIT CLI test: numba is not installed");
        return;
    }
    let (fixture, _stream) =
        spawn_ready_python_fixture(native_scripts::NUMBA_JIT, b"ready").expect("Numba fixture");
    let pid = fixture.pid().to_string();
    for flags in [
        vec!["--native"],
        vec!["--native", "--native-all-threads"],
        vec!["--native-only"],
    ] {
        let mut args = vec!["dump", "--pid", &pid, "--no-source"];
        args.extend_from_slice(&flags);
        let output = super::common::run_chronon(&args);
        let text = super::common::combined_output(&output);
        assert!(output.status.success(), "{flags:?}: {text}");
        assert!(text.contains("chronon_numba_kernel"), "{flags:?}: {text}");
        if flags[0] == "--native" {
            assert!(text.contains("python_caller"), "{flags:?}: {text}");
        }
    }
    for flags in [
        vec!["--native"],
        vec!["--native", "--native-all-threads"],
        vec!["--native-only"],
        vec!["--perf"],
    ] {
        let profile = tempfile::NamedTempFile::new().unwrap();
        let mut args = vec![
            "run",
            "--pid",
            &pid,
            "-d",
            "1",
            "-f",
            "stackcollapse",
            "-o",
            profile.path().to_str().unwrap(),
        ];
        args.extend_from_slice(&flags);
        let output = super::common::run_chronon(&args);
        let text = super::common::combined_output(&output);
        if flags[0] == "--perf"
            && !output.status.success()
            && (text.contains("Operation not permitted") || text.contains("Permission denied"))
        {
            eprintln!("Skipping perf JIT integration: {text}");
            continue;
        }
        assert!(output.status.success(), "{flags:?}: {text}");
        let stacks = std::fs::read_to_string(profile.path()).unwrap();
        assert!(
            stacks.contains("chronon_numba_kernel"),
            "{flags:?}: {stacks}"
        );
        if flags[0] == "--native" {
            assert!(
                stacks
                    .lines()
                    .any(|line| line.contains("chronon_numba_kernel")
                        && line.contains("python_caller")),
                "{flags:?}: {stacks}"
            );
        }
    }
}

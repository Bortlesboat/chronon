//! API tests for the chronon public API surface.

pub mod common;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;

use chronon::is_python_process;
use chronon::{Frame, SamplerBuilder, SamplerError};

use common::{
    accept_with_timeout, create_server_socket_ephemeral, retry_with_backoff, wait_for_signal,
    wait_for_signals, PythonFixture,
};

const MAX_TRIES: usize = 10;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "common/rust_hybrid_fixture.rs"]
mod rust_hybrid_fixture;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use rust_hybrid_fixture::{LineRange, PythonRustHybridFixture, RustHybridScenario};

mod sampler_api {
    use super::*;

    /// Test `SamplerBuilder::default().attach()` basic functionality
    #[test]
    fn test_sampler_attach() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r"
import socket, time
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b'ready\n')
time.sleep(10)
"
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");

        // WHEN
        let result = SamplerBuilder::default().attach(fixture.pid());

        // THEN
        assert!(
            result.is_ok(),
            "SamplerBuilder::attach should succeed: {:?}",
            result.err()
        );
    }

    /// Test that native+blocking matches the CLI configuration.
    #[test]
    fn test_native_blocking_is_supported() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r"
import socket, time
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b'ready\n')
time.sleep(10)
"
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");

        // WHEN
        let result = SamplerBuilder::default()
            .native()
            .blocking()
            .attach(fixture.pid());

        // THEN
        if let Err(error) = result {
            panic!("native + blocking should attach: {error}");
        }
    }

    /// Test `Sampler::sample()` returns a `StackTrace`
    #[test]
    fn test_sampler_sample() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r"
import socket, time

def deep_function():
    time.sleep(10)

def middle_function():
    deep_function()

def outer_function():
    middle_function()

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b'ready\n')
outer_function()
"
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");
        let mut sampler = retry_with_backoff(MAX_TRIES, || {
            SamplerBuilder::default()
                .attach(fixture.pid())
                .map_err(|e| e.to_string())
        })
        .expect("Failed to attach");

        // WHEN
        let trace = sampler.sample().expect("Sample failed");

        // THEN
        assert!(
            !trace.threads().is_empty(),
            "StackTrace should have threads"
        );
        let has_deep = trace
            .threads()
            .iter()
            .any(|t| t.frames().iter().any(|f| f.func_name() == "deep_function"));
        assert!(has_deep, "Should find deep_function in stack trace");
    }

    /// Test `Sampler::python_version()` returns valid version
    #[test]
    fn test_sampler_python_version() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r"
import socket, time
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b'ready\n')
time.sleep(10)
"
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");
        let sampler = retry_with_backoff(MAX_TRIES, || {
            SamplerBuilder::default()
                .attach(fixture.pid())
                .map_err(|e| e.to_string())
        })
        .expect("Failed to attach");

        // WHEN
        let (major, minor, _micro) = sampler.python_version();

        // THEN
        assert!(major == 3, "Major version should be 3, got {major}");
        assert!(minor >= 12, "Minor version should be >= 12, got {minor}");
    }
}

mod frame_api {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn test_python_frame() {
        // GIVEN
        let frame = Frame::Python {
            function: Rc::from("my_function"),
            file: Rc::from("/path/to/module.py"),
            line: 42,
            end_line: 45,
            column: 4,
            end_column: 20,
            opcode: Some(100),
        };

        // WHEN
        let is_native = frame.is_native();
        let func_name = frame.func_name();
        let file_name = frame.file_name();
        let line = frame.line();
        let end_line = frame.end_line();
        let column = frame.column();
        let end_column = frame.end_column();
        let opcode = frame.opcode();

        // THEN
        assert!(!is_native);
        assert_eq!(func_name, "my_function");
        assert_eq!(file_name, "/path/to/module.py");
        assert_eq!(line, Some(42));
        assert_eq!(end_line, Some(45));
        assert_eq!(column, Some(4));
        assert_eq!(end_column, Some(20));
        assert_eq!(opcode, Some(100));
    }

    #[test]
    fn test_python_frame_negative_values() {
        // GIVEN
        let frame = Frame::Python {
            function: Rc::from("func"),
            file: Rc::from("file.py"),
            line: 1,
            end_line: -1,
            column: -1,
            end_column: -1,
            opcode: None,
        };

        // WHEN
        let end_line = frame.end_line();
        let column = frame.column();
        let end_column = frame.end_column();

        // THEN
        assert_eq!(end_line, None);
        assert_eq!(column, None);
        assert_eq!(end_column, None);
    }

    #[test]
    fn test_native_frame() {
        // GIVEN
        let frame = Frame::Native {
            function: Rc::from("malloc"),
            module: Rc::from("/lib/libc.so.6"),
            line: Some(123),
        };

        // WHEN
        let is_native = frame.is_native();
        let func_name = frame.func_name();
        let file_name = frame.file_name();
        let line = frame.line();
        let end_line = frame.end_line();
        let column = frame.column();
        let end_column = frame.end_column();
        let opcode = frame.opcode();

        // THEN
        assert!(is_native);
        assert_eq!(func_name, "malloc");
        assert_eq!(file_name, "/lib/libc.so.6");
        assert_eq!(line, Some(123));
        assert_eq!(end_line, None);
        assert_eq!(column, None);
        assert_eq!(end_column, None);
        assert_eq!(opcode, None);
    }
}

mod error_api {
    use super::*;

    #[test]
    fn test_sampler_error_display() {
        // GIVEN
        let not_python_err = SamplerError::NotPython;
        let permission_err = SamplerError::PermissionDenied {
            source: chronon::Error::permission_denied("test permission"),
        };
        let attach_err = SamplerError::Attach {
            source: chronon::Error::InvalidData("test attach".to_string()),
        };
        let sample_err = SamplerError::Sample {
            source: chronon::Error::InvalidData("test sample".to_string()),
        };

        // WHEN
        let not_python_display = format!("{not_python_err}");
        let permission_display = format!("{permission_err}");
        let attach_display = format!("{attach_err}");
        let sample_display = format!("{sample_err}");

        // THEN
        assert!(not_python_display.contains("Python"));
        assert!(permission_display.contains("permission"));
        assert!(attach_display.contains("attach"));
        assert!(sample_display.contains("sample"));
    }
}

mod utility_functions {
    use super::*;

    #[test]
    fn test_is_python_process() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r"
import socket, time
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b'ready\n')
time.sleep(10)
"
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");

        // WHEN
        let result = retry_with_backoff(MAX_TRIES, || {
            if matches!(is_python_process(fixture.pid()), Ok(true)) {
                Ok(())
            } else {
                Err("Not detected as Python process")
            }
        });

        // THEN
        assert!(result.is_ok(), "Should detect Python process");
    }
}

mod cache_behavior {
    use super::*;

    #[test]
    fn test_multiple_samples_with_cache() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r"
import socket, time
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b'ready\n')
time.sleep(10)
"
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");
        let mut sampler = retry_with_backoff(MAX_TRIES, || {
            SamplerBuilder::default()
                .attach(fixture.pid())
                .map_err(|e| e.to_string())
        })
        .expect("Failed to attach");

        // WHEN / THEN
        for i in 0..5 {
            let trace = sampler
                .sample()
                .unwrap_or_else(|_| panic!("Sample {i} failed"));
            assert!(
                !trace.threads().is_empty(),
                "Sample {i} should have threads"
            );
        }
    }
}

mod native_mode {
    use super::*;

    #[derive(Clone, Copy)]
    struct ExpectedFrame {
        function: &'static str,
        is_native: bool,
    }

    const EXPECTED_SINGLE_THREAD_HYBRID_STACK: &[ExpectedFrame] = &[
        ExpectedFrame {
            function: "rust_leaf",
            is_native: true,
        },
        ExpectedFrame {
            function: "py_callback",
            is_native: false,
        },
        ExpectedFrame {
            function: "rust_middle",
            is_native: true,
        },
        ExpectedFrame {
            function: "rust_entry",
            is_native: true,
        },
        ExpectedFrame {
            function: "<module>",
            is_native: false,
        },
    ];

    const EXPECTED_MIXED_THREAD_HYBRID_STACK: &[ExpectedFrame] = &[
        ExpectedFrame {
            function: "rust_leaf",
            is_native: true,
        },
        ExpectedFrame {
            function: "py_callback",
            is_native: false,
        },
        ExpectedFrame {
            function: "rust_middle",
            is_native: true,
        },
        ExpectedFrame {
            function: "rust_entry",
            is_native: true,
        },
    ];

    /// Line expectation for frame metadata assertions.
    /// Currently only `Range` is used; `Exact(u32)` will be added once
    /// line-number stability permits exact matching.
    enum LineExpectation {
        Range(LineRange),
    }

    // These assertion helpers mirror tests/integration/native.rs but operate
    // on the public `Frame` API. See also: python/tests/test_integration_recording.py.

    fn extract_expected_subsequence<'a>(
        frames: &'a [Frame],
        expected: &[ExpectedFrame],
    ) -> Option<Vec<&'a Frame>> {
        let mut matched = Vec::with_capacity(expected.len());
        let mut next = 0;

        for frame in frames {
            let expected_frame = expected.get(next)?;
            if frame.func_name() == expected_frame.function
                && frame.is_native() == expected_frame.is_native
            {
                matched.push(frame);
                next += 1;
                if next == expected.len() {
                    return Some(matched);
                }
            }
        }

        None
    }

    fn assert_native_frame_metadata(
        frame: &Frame,
        library_file_name: &str,
        line_expectation: LineExpectation,
    ) {
        assert!(frame.is_native(), "Expected native frame, got {:?}", frame);
        assert_eq!(
            frame.file_name(),
            frame.file_name().trim(),
            "Native module path should not contain surrounding whitespace",
        );
        assert!(
            !frame.file_name().is_empty() && !frame.file_name().contains("<unknown>"),
            "Expected native module path, got {}",
            frame.file_name(),
        );
        assert!(
            frame.file_name().ends_with(library_file_name),
            "Expected native module path to end with {}, got {}",
            library_file_name,
            frame.file_name(),
        );

        let line = frame.line().unwrap_or_else(|| {
            panic!(
                "Expected native frame {} to have a line number",
                frame.func_name()
            )
        }) as u32;
        match line_expectation {
            LineExpectation::Range(range) => {
                assert!(
                    range.contains(line),
                    "Expected native frame {} line {} to be within {}..={}",
                    frame.func_name(),
                    line,
                    range.start,
                    range.end,
                );
            }
        }
    }

    fn assert_python_frame_metadata(frame: &Frame, function: &str, script_path: &Path, line: u32) {
        assert!(!frame.is_native(), "Expected Python frame, got {:?}", frame);
        assert_eq!(frame.func_name(), function);
        assert_eq!(
            frame.file_name(),
            script_path.to_string_lossy(),
            "Expected Python frame {} to resolve to script {}",
            function,
            script_path.display(),
        );
        assert_eq!(
            frame.line(),
            Some(line as i32),
            "Expected Python frame {} to resolve to line {}",
            function,
            line,
        );
    }

    fn assert_single_thread_hybrid_frames(fixture: &PythonRustHybridFixture, frames: &[&Frame]) {
        let markers = fixture.source_markers();
        assert_eq!(frames.len(), EXPECTED_SINGLE_THREAD_HYBRID_STACK.len());
        assert_eq!(
            frames
                .iter()
                .map(|frame| frame.func_name())
                .collect::<Vec<_>>(),
            EXPECTED_SINGLE_THREAD_HYBRID_STACK
                .iter()
                .map(|frame| frame.function)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            frames
                .iter()
                .map(|frame| frame.is_native())
                .collect::<Vec<_>>(),
            EXPECTED_SINGLE_THREAD_HYBRID_STACK
                .iter()
                .map(|frame| frame.is_native)
                .collect::<Vec<_>>()
        );

        assert_native_frame_metadata(
            frames[0],
            fixture.library_file_name(),
            LineExpectation::Range(markers.rust_leaf_line_range),
        );
        assert_python_frame_metadata(
            frames[1],
            "py_callback",
            fixture.script_path(),
            fixture.py_callback_line(),
        );
        assert_native_frame_metadata(
            frames[2],
            fixture.library_file_name(),
            LineExpectation::Range(LineRange {
                start: markers.rust_middle_line.saturating_sub(1),
                end: markers.rust_middle_line,
            }),
        );
        assert_native_frame_metadata(
            frames[3],
            fixture.library_file_name(),
            LineExpectation::Range(LineRange {
                start: markers.rust_entry_line.saturating_sub(1),
                end: markers.rust_entry_line,
            }),
        );
        assert_python_frame_metadata(
            frames[4],
            "<module>",
            fixture.script_path(),
            fixture
                .module_line()
                .expect("single-thread fixture should have module line"),
        );
    }

    fn assert_mixed_thread_hybrid_frames(fixture: &PythonRustHybridFixture, frames: &[&Frame]) {
        let markers = fixture.source_markers();
        assert_eq!(frames.len(), EXPECTED_MIXED_THREAD_HYBRID_STACK.len());
        assert_eq!(
            frames
                .iter()
                .map(|frame| frame.func_name())
                .collect::<Vec<_>>(),
            EXPECTED_MIXED_THREAD_HYBRID_STACK
                .iter()
                .map(|frame| frame.function)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            frames
                .iter()
                .map(|frame| frame.is_native())
                .collect::<Vec<_>>(),
            EXPECTED_MIXED_THREAD_HYBRID_STACK
                .iter()
                .map(|frame| frame.is_native)
                .collect::<Vec<_>>()
        );

        assert_native_frame_metadata(
            frames[0],
            fixture.library_file_name(),
            LineExpectation::Range(markers.rust_leaf_line_range),
        );
        assert_python_frame_metadata(
            frames[1],
            "py_callback",
            fixture.script_path(),
            fixture.py_callback_line(),
        );
        assert_native_frame_metadata(
            frames[2],
            fixture.library_file_name(),
            LineExpectation::Range(LineRange {
                start: markers.rust_middle_line.saturating_sub(1),
                end: markers.rust_middle_line,
            }),
        );
        assert_native_frame_metadata(
            frames[3],
            fixture.library_file_name(),
            LineExpectation::Range(LineRange {
                start: markers.rust_entry_line.saturating_sub(1),
                end: markers.rust_entry_line,
            }),
        );
    }

    fn assert_mixed_main_thread(fixture: &PythonRustHybridFixture, frames: &[Frame]) {
        let module_line = fixture
            .module_line()
            .expect("mixed-thread fixture should have module line");
        let module_frame = frames
            .iter()
            .find(|frame| {
                !frame.is_native()
                    && frame.func_name() == "<module>"
                    && frame.line() == Some(module_line as i32)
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
            frames.iter().map(Frame::func_name).collect::<Vec<_>>(),
        );
    }

    #[test]
    fn test_native_mode_sampling() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r"
import socket, time
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b'ready\n')
time.sleep(10)
"
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");
        let mut sampler = retry_with_backoff(MAX_TRIES, || {
            SamplerBuilder::default()
                .native()
                .attach(fixture.pid())
                .map_err(|e| e.to_string())
        })
        .expect("Failed to attach with native mode");

        // WHEN
        let trace = sampler.sample().expect("Sample failed");
        let thread = trace.threads().first().unwrap();
        let frames = thread.frames();

        // THEN
        assert!(
            !trace.threads().is_empty(),
            "Should have at least one thread"
        );
        assert!(!frames.is_empty(), "Should have frames in native mode");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn test_native_mode_sampling_python_rust_interleaving() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let fixture = PythonRustHybridFixture::spawn(port, RustHybridScenario::SingleThread);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");

        let mut sampler = retry_with_backoff(MAX_TRIES, || {
            SamplerBuilder::default()
                .native()
                .attach(fixture.pid())
                .map_err(|e| e.to_string())
        })
        .expect("Failed to attach with native mode");

        // WHEN
        retry_with_backoff(MAX_TRIES, || {
            let trace = sampler.sample().map_err(|e| e.to_string())?;
            let matched_frames = trace
                .threads()
                .iter()
                .find_map(|thread| {
                    extract_expected_subsequence(
                        thread.frames(),
                        EXPECTED_SINGLE_THREAD_HYBRID_STACK,
                    )
                })
                .ok_or_else(|| "Expected Python/Rust hybrid frame order not found".to_string())?;
            assert_single_thread_hybrid_frames(&fixture, &matched_frames);
            Ok::<(), String>(())
        })
        .expect("Failed to sample expected Python/Rust hybrid stack");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn test_native_mode_sampling_python_rust_mixed_threads() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let fixture = PythonRustHybridFixture::spawn(port, RustHybridScenario::MixedThreads);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signals(&mut stream, &[b"hybrid_ready", b"native_ready"]).expect("Signals failed");

        let mut sampler = retry_with_backoff(MAX_TRIES, || {
            SamplerBuilder::default()
                .native()
                .attach(fixture.pid())
                .map_err(|e| e.to_string())
        })
        .expect("Failed to attach with native mode");

        // WHEN
        let module_line = fixture
            .module_line()
            .expect("mixed-thread fixture should have module line");
        retry_with_backoff(MAX_TRIES, || {
            let trace = sampler.sample().map_err(|e| e.to_string())?;
            let hybrid_frames = trace
                .threads()
                .iter()
                .find_map(|thread| {
                    extract_expected_subsequence(
                        thread.frames(),
                        EXPECTED_MIXED_THREAD_HYBRID_STACK,
                    )
                })
                .ok_or_else(|| "Expected mixed hybrid thread shape not found".to_string())?;
            let main_thread = trace
                .threads()
                .iter()
                .find(|thread| {
                    let frames = thread.frames();
                    frames.iter().any(|frame| {
                        !frame.is_native()
                            && frame.func_name() == "<module>"
                            && frame.file_name() == fixture.script_path().to_string_lossy()
                            && frame.line() == Some(module_line as i32)
                    })
                })
                .ok_or_else(|| "Expected mixed main thread shape not found".to_string())?;
            assert_mixed_thread_hybrid_frames(&fixture, &hybrid_frames);
            assert_mixed_main_thread(&fixture, main_thread.frames());
            Ok::<(), String>(())
        })
        .expect("Failed to sample expected mixed-thread Python/Rust hybrid stacks");
    }
}

/// Regression tests for `_PyRuntime` selection with duplicate loaded images.
mod runtime_selection {
    use super::*;

    /// Python that `dlopen`s a *copy* of libpython, creating a second,
    /// uninitialised `_PyRuntime` whose `xdebugpy` cookie matches the real one
    /// (CPython gh-144563), then spins. It reports one line: `ready` once both
    /// are mapped, or `no-shared-libpython` when the interpreter has no shared
    /// libpython to copy.
    fn duplicate_libpython_script(port: u16) -> String {
        format!(
            r#"
import os, socket, sysconfig, time
soname = sysconfig.get_config_var("INSTSONAME")
libdir = sysconfig.get_config_var("LIBDIR")
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(("localhost", {port}))
src = os.path.join(libdir, soname) if soname and libdir else None
if src is None or not os.path.exists(src):
    sock.sendall(b"no-shared-libpython\n")
    while True:
        time.sleep(0.05)
else:
    import ctypes, shutil, tempfile
    with tempfile.TemporaryDirectory() as tmpdir:
        dup = os.path.join(tmpdir, soname)
        shutil.copy2(src, dup)
        ctypes.CDLL(dup)
        sock.sendall(b"ready\n")
        while True:
            time.sleep(0.05)
"#
        )
    }

    #[test]
    fn attaches_past_duplicate_uninitialised_pyruntime() {
        use std::io::Read;
        use std::time::Duration;

        // GIVEN a process with a real runtime plus an uninitialised duplicate.
        let (listener, port) = create_server_socket_ephemeral();
        let fixture = PythonFixture::spawn_script(&duplicate_libpython_script(port));
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");

        // The fixture sends exactly one line: `ready` or `no-shared-libpython`.
        let mut buf = [0u8; 64];
        let n = stream.read(&mut buf).expect("read fixture signal");
        let signal = String::from_utf8_lossy(&buf[..n]);
        if signal.trim() == "no-shared-libpython" {
            eprintln!("skipping: no shared libpython to copy for the dlopen repro");
            return;
        }
        assert_eq!(signal.trim(), "ready", "unexpected fixture signal");

        // WHEN / THEN attach must pick the live runtime, not the duplicate.
        let mut sampler = retry_with_backoff(MAX_TRIES, || {
            SamplerBuilder::default()
                .attach(fixture.pid())
                .map_err(|e| e.to_string())
        })
        .expect("attach should skip the uninitialised duplicate and find the live runtime");

        let trace = sampler
            .sample()
            .expect("sampling the live runtime should succeed");
        assert!(!trace.threads().is_empty(), "expected at least one thread");
    }
}

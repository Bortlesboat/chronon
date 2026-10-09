//! API tests for the chronon public API surface.

use crate::common;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;

use chronon::is_python_process;
use chronon::{FrameList, FrameRef, Sampler, SamplerError, SamplingOptions};

use common::{
    accept_with_timeout, create_server_socket_ephemeral, retry_with_backoff,
    setup_python_with_socket, wait_for_signal, wait_for_signals, PythonFixture,
};

use crate::support::MAX_TRIES;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::support::{LineRange, PythonRustHybridFixture, RustHybridScenario};

mod sampler_api {
    use super::*;

    #[test]
    fn test_sampler_attach() {
        // GIVEN
        let (fixture, _stream) = setup_python_with_socket(10);

        // WHEN
        let result = Sampler::attach(fixture.pid(), SamplingOptions::default());

        // THEN
        assert!(
            result.is_ok(),
            "Sampler::attach should succeed: {:?}",
            result.err()
        );
    }

    /// Test that native+blocking matches the CLI configuration.
    #[test]
    fn test_native_blocking_is_supported() {
        // GIVEN
        let (fixture, _stream) = setup_python_with_socket(10);

        // WHEN
        let result = Sampler::attach(
            fixture.pid(),
            SamplingOptions {
                native: true,
                blocking: true,
                ..Default::default()
            },
        );

        // THEN
        if let Err(error) = result {
            panic!("native + blocking should attach: {error}");
        }
    }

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
            Sampler::attach(fixture.pid(), SamplingOptions::default()).map_err(|e| e.to_string())
        })
        .expect("Failed to attach");

        // WHEN
        let trace = sampler.sample().expect("Sample failed");

        // THEN
        assert!(
            trace
                .iter()
                .any(|interpreter| !interpreter.threads.is_empty()),
            "sample should have threads"
        );
        let has_deep = trace
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .any(|t| t.stack.iter_all().any(|f| f.func_name() == "deep_function"));
        assert!(has_deep, "Should find deep_function in stack trace");
    }

    /// Test `Sampler::python_version()` returns valid version
    #[test]
    fn test_sampler_python_version() {
        // GIVEN
        let (fixture, _stream) = setup_python_with_socket(10);
        let sampler = retry_with_backoff(MAX_TRIES, || {
            Sampler::attach(fixture.pid(), SamplingOptions::default()).map_err(|e| e.to_string())
        })
        .expect("Failed to attach");

        // WHEN
        let (major, minor, _micro) = sampler.python_version();

        // THEN
        assert!(major == 3, "Major version should be 3, got {major}");
        assert!(minor >= 12, "Minor version should be >= 12, got {minor}");
    }
}

mod error_api {
    use super::*;

    #[test]
    fn test_sampler_error_display() {
        // GIVEN
        let not_python_err = SamplerError::NotPython;
        let permission_err = SamplerError::PermissionDenied {
            source: chronon_process::Error::permission_denied("test permission").into(),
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
        let (fixture, _stream) = setup_python_with_socket(10);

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
        let (fixture, _stream) = setup_python_with_socket(10);
        let mut sampler = retry_with_backoff(MAX_TRIES, || {
            Sampler::attach(fixture.pid(), SamplingOptions::default()).map_err(|e| e.to_string())
        })
        .expect("Failed to attach");

        let retained = sampler.sample().expect("initial sample");
        let signature = |interpreters: &[chronon::InterpreterResult]| {
            interpreters
                .iter()
                .flat_map(|interpreter| {
                    interpreter.threads.iter().map(move |thread| {
                        (
                            interpreter.interpreter_id,
                            thread.thread_id,
                            thread.status,
                            thread
                                .stack
                                .iter_all()
                                .map(|frame| {
                                    let FrameRef::Python(frame) = frame else {
                                        panic!("Python-only sampler returned a native frame");
                                    };
                                    frame.clone()
                                })
                                .collect::<Vec<_>>(),
                        )
                    })
                })
                .collect::<Vec<_>>()
        };
        let expected = signature(&retained);
        assert_eq!(
            retained
                .iter()
                .map(|interpreter| interpreter.threads.len())
                .sum::<usize>(),
            1
        );

        // WHEN
        for _ in 0..5 {
            let next = sampler.sample().expect("repeated sample");

            // THEN
            assert_eq!(signature(&next), expected);
            assert_eq!(signature(&retained), expected);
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

    fn extract_expected_subsequence<'a>(
        frames: &'a FrameList,
        expected: &[ExpectedFrame],
    ) -> Option<Vec<FrameRef<'a>>> {
        let mut matched = Vec::with_capacity(expected.len());
        let mut next = 0;

        for frame in frames.iter_all() {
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
        frame: &FrameRef<'_>,
        library_file_name: &str,
        range: LineRange,
    ) {
        let FrameRef::Native(native) = frame else {
            panic!("expected native frame");
        };
        let symbol = native.symbol().expect("expected symbolized native frame");
        let module = frame.module_or_unknown();
        assert_eq!(module, module.trim());
        assert!(
            module.ends_with(library_file_name),
            "unexpected native module {module}"
        );
        let line = symbol.line().expect("expected native source line");
        assert!(
            range.contains(line),
            "expected {} line {line} within {}..={}",
            frame.func_name(),
            range.start,
            range.end
        );
    }

    fn assert_python_frame_metadata(
        frame: &FrameRef<'_>,
        function: &str,
        script_path: &Path,
        line: u32,
    ) {
        let FrameRef::Python(python) = frame else {
            panic!("expected Python frame");
        };
        assert_eq!(
            (
                python.func_name.as_ref(),
                python.file_name.as_ref(),
                python.location.line()
            ),
            (function, script_path.to_str().unwrap(), Some(line as i32)),
        );
    }

    fn assert_single_thread_hybrid_frames(
        fixture: &PythonRustHybridFixture,
        frames: &[FrameRef<'_>],
    ) {
        assert_eq!(frames.len(), EXPECTED_SINGLE_THREAD_HYBRID_STACK.len());
        assert_hybrid_worker_frames(fixture, &frames[..4]);
        assert_python_frame_metadata(
            &frames[4],
            "<module>",
            fixture.script_path(),
            fixture
                .module_line()
                .expect("single-thread fixture should have module line"),
        );
    }

    fn assert_hybrid_worker_frames(fixture: &PythonRustHybridFixture, frames: &[FrameRef<'_>]) {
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

    fn assert_mixed_main_thread(fixture: &PythonRustHybridFixture, frames: &FrameList) {
        let module_line = fixture
            .module_line()
            .expect("mixed-thread fixture module line");
        let module_frame = frames
            .iter_all()
            .find(|frame| {
                frame.as_python().is_some_and(|python| {
                    python.func_name.as_ref() == "<module>"
                        && python.location.line() == Some(module_line as i32)
                })
            })
            .expect("expected main-thread module frame");
        assert_python_frame_metadata(
            &module_frame,
            "<module>",
            fixture.script_path(),
            module_line,
        );
        assert!(
            frames.iter_all().all(|frame| !matches!(
                frame.func_name(),
                "rust_leaf" | "rust_middle" | "rust_entry" | "py_callback"
            )),
            "main Python thread contains Rust hybrid worker frames",
        );
    }

    #[test]
    fn test_native_mode_sampling() {
        // GIVEN
        let (fixture, _stream) = setup_python_with_socket(10);
        let mut sampler = retry_with_backoff(MAX_TRIES, || {
            Sampler::attach(
                fixture.pid(),
                SamplingOptions {
                    native: true,
                    ..Default::default()
                },
            )
            .map_err(|e| e.to_string())
        })
        .expect("Failed to attach with native mode");

        // WHEN
        // Native capture may first report a thread whose stop is pending.
        let trace = crate::support::poll_with_backoff(MAX_TRIES, || {
            let trace = sampler.sample().expect("Sample failed");
            let first = trace
                .iter()
                .flat_map(|interpreter| &interpreter.threads)
                .next()?;
            (!first.stack.is_empty()).then_some(trace)
        })
        .expect("native thread stack remained empty while waiting for its stop");
        let thread = trace
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .next()
            .unwrap();
        let frames = &thread.stack;

        // THEN
        assert!(
            trace
                .iter()
                .any(|interpreter| !interpreter.threads.is_empty()),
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
            Sampler::attach(
                fixture.pid(),
                SamplingOptions {
                    native: true,
                    ..Default::default()
                },
            )
            .map_err(|e| e.to_string())
        })
        .expect("Failed to attach with native mode");

        // WHEN
        retry_with_backoff(MAX_TRIES, || {
            let trace = sampler.sample().map_err(|e| e.to_string())?;
            let matched_frames = trace
                .iter()
                .flat_map(|interpreter| &interpreter.threads)
                .find_map(|thread| {
                    extract_expected_subsequence(&thread.stack, EXPECTED_SINGLE_THREAD_HYBRID_STACK)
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
            Sampler::attach(
                fixture.pid(),
                SamplingOptions {
                    native: true,
                    ..Default::default()
                },
            )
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
                .iter()
                .flat_map(|interpreter| &interpreter.threads)
                .find_map(|thread| {
                    extract_expected_subsequence(&thread.stack, EXPECTED_MIXED_THREAD_HYBRID_STACK)
                })
                .ok_or_else(|| "Expected mixed hybrid thread shape not found".to_string())?;
            let main_thread = trace
                .iter()
                .flat_map(|interpreter| &interpreter.threads)
                .find(|thread| {
                    let frames = &thread.stack;
                    frames.iter_all().any(|frame| {
                        frame.as_python().is_some_and(|python| {
                            python.func_name.as_ref() == "<module>"
                                && python.file_name.as_ref()
                                    == fixture.script_path().to_string_lossy()
                                && python.location.line() == Some(module_line as i32)
                        })
                    })
                })
                .ok_or_else(|| "Expected mixed main thread shape not found".to_string())?;
            assert_hybrid_worker_frames(&fixture, &hybrid_frames);
            assert_mixed_main_thread(&fixture, &main_thread.stack);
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
    fn native_attach_uses_initialized_duplicate_libpython_image() {
        use std::io::Read;
        use std::time::Duration;

        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let fixture = PythonFixture::spawn_script(&duplicate_libpython_script(port));
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");

        let mut buf = [0u8; 64];
        let n = stream.read(&mut buf).expect("read fixture signal");
        let signal = String::from_utf8_lossy(&buf[..n]);
        if signal.trim() == "no-shared-libpython" {
            eprintln!("skipping: no shared libpython to copy for the dlopen repro");
            return;
        }
        assert_eq!(signal.trim(), "ready", "unexpected fixture signal");

        // WHEN
        let mut sampler = retry_with_backoff(MAX_TRIES, || {
            Sampler::attach(
                fixture.pid(),
                SamplingOptions {
                    native: true,
                    ..Default::default()
                },
            )
            .map_err(|e| e.to_string())
        })
        .expect("native attach should bind the initialized libpython load instance");

        // THEN
        let trace = sampler
            .sample()
            .expect("hybrid sampling should use the same initialized runtime image");
        assert!(
            trace
                .iter()
                .any(|interpreter| !interpreter.threads.is_empty()),
            "expected at least one thread"
        );
    }
}

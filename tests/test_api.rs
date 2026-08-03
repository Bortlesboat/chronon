//! API tests for the chronon public API surface.

pub mod common;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;

use chronon::ApiThreadStatus;
use chronon::{is_prerelease_version, is_python_process};
use chronon::{sample, Frame, Sampler, SamplerError};

use std::time::Duration;

pub use common::{
    accept_with_timeout, create_server_socket_ephemeral, setup_python_with_socket, wait_for_signal,
    wait_for_signals, PythonFixture,
};

const MAX_TRIES: usize = 10;
const INITIAL_BACKOFF: Duration = Duration::from_millis(50);
const MAX_BACKOFF: Duration = Duration::from_secs(1);

fn retry_with_backoff<T, E, F>(max_tries: usize, mut f: F) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
{
    let mut delay = INITIAL_BACKOFF;
    for attempt in 0..max_tries {
        match f() {
            Ok(val) => return Ok(val),
            Err(e) if attempt + 1 == max_tries => return Err(e),
            Err(_) => {
                std::thread::sleep(delay);
                delay = std::cmp::min(delay * 2, MAX_BACKOFF);
            }
        }
    }
    unreachable!()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "common/rust_hybrid_fixture.rs"]
mod rust_hybrid_fixture;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use rust_hybrid_fixture::CompiledRustHybridFixture;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rust_hybrid_fixture::{LineRange, RustHybridScenario, SourceLineMarkers};

// NOTE: This struct is duplicated in tests/integration/support.rs because the two
// test binaries use different `PythonFixture` types with incompatible module structures.
// Keep both copies in sync when modifying fields or method signatures.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct PythonRustHybridFixture {
    python: PythonFixture,
    compiled: CompiledRustHybridFixture,
    py_callback_line: u32,
    module_line: Option<u32>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl PythonRustHybridFixture {
    fn spawn(port: u16, scenario: RustHybridScenario) -> Self {
        let compiled = CompiledRustHybridFixture::build();
        let rendered = compiled.render_script(port, scenario);
        let python = PythonFixture::spawn_script_named(&rendered.script, "rust_hybrid_fixture.py");

        Self {
            python,
            compiled,
            py_callback_line: rendered.py_callback_line,
            module_line: rendered.module_line,
        }
    }

    fn pid(&self) -> i32 {
        self.python.pid()
    }

    fn library_file_name(&self) -> &str {
        self.compiled.library_file_name()
    }

    fn script_path(&self) -> &Path {
        self.python.script_path.as_path()
    }

    fn py_callback_line(&self) -> u32 {
        self.py_callback_line
    }

    fn module_line(&self) -> Option<u32> {
        self.module_line
    }

    fn source_markers(&self) -> SourceLineMarkers {
        self.compiled.source_markers()
    }
}

mod sampler_api {
    use super::*;

    /// Test `Sampler::attach()` basic functionality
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
        let result = Sampler::attach(fixture.pid());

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
        let result = Sampler::builder().native().blocking().attach(fixture.pid());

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
            Sampler::attach(fixture.pid()).map_err(|e| e.to_string())
        })
        .expect("Failed to attach");

        // WHEN
        let trace = sampler.sample().expect("Sample failed");

        // THEN
        assert!(!trace.is_empty(), "StackTrace should have threads");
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
            Sampler::attach(fixture.pid()).map_err(|e| e.to_string())
        })
        .expect("Failed to attach");

        // WHEN
        let (major, minor, _micro) = sampler.python_version();

        // THEN
        assert!(major == 3, "Major version should be 3, got {major}");
        assert!(minor >= 12, "Minor version should be >= 12, got {minor}");
    }
}

mod recorder_api {
    use super::*;
    use chronon::Recorder;
    use chronon_formats::collectors::binary_format::ProfileReader;
    use chronon_formats::collectors::BinaryCollector;
    use std::num::NonZeroU64;

    fn attached_sampler() -> (PythonFixture, std::net::TcpStream, Sampler) {
        let (fixture, stream) = setup_python_with_socket(10);
        let sampler = retry_with_backoff(MAX_TRIES, || {
            Sampler::attach(fixture.pid()).map_err(|error| error.to_string())
        })
        .expect("Failed to attach");
        (fixture, stream, sampler)
    }

    fn binary_collector(sampler: &Sampler, output: &Path) -> BinaryCollector {
        let (major, minor, micro) = sampler.python_version();
        let python_version = (
            u8::try_from(major).expect("Python major version fits the profile format"),
            u8::try_from(minor).expect("Python minor version fits the profile format"),
            u8::try_from(micro).expect("Python micro version fits the profile format"),
        );
        BinaryCollector::new(
            output,
            python_version,
            1_000_000,
            NonZeroU64::new(1_000),
            false,
        )
        .expect("Failed to create binary collector")
    }

    #[test]
    fn recorder_snapshots_and_finishes_readable_profiles() {
        let (_fixture, _stream, sampler) = attached_sampler();
        let temp = tempfile::tempdir().expect("Failed to create temp directory");
        let output = temp.path().join("profile.bin");
        // Linux filesystems accept arbitrary non-NUL path bytes, so exercise
        // the Path-based API with a non-UTF-8 filename there. Darwin rejects
        // that byte sequence at open(2) with EILSEQ; keep the same snapshot
        // coverage on macOS using a valid filesystem name.
        #[cfg(target_os = "linux")]
        let snapshot = {
            use std::os::unix::ffi::OsStringExt;
            temp.path()
                .join(std::ffi::OsString::from_vec(b"snapshot-\xff.bin".to_vec()))
        };
        #[cfg(not(target_os = "linux"))]
        let snapshot = temp.path().join("snapshot.bin");
        let collector = binary_collector(&sampler, &output);
        let mut recorder = Recorder::new(sampler, collector);

        recorder.sample_once(1_001_000).expect("Failed to sample");
        let missing_parent = temp.path().join("missing").join("snapshot.bin");
        let error = recorder
            .snapshot(&missing_parent)
            .expect_err("Missing snapshot parent should fail");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        recorder.snapshot(&snapshot).expect("Failed to snapshot");

        let snapshot_reader = ProfileReader::open(&snapshot).expect("Failed to read snapshot");
        let snapshot_count = u64::from(snapshot_reader.sample_count());
        assert!(snapshot_count > 0);

        recorder.sample_once(1_002_000).expect("Failed to sample");
        let final_count = recorder.finish().expect("Failed to finish");
        let final_reader = ProfileReader::open(&output).expect("Failed to read final profile");
        assert_eq!(u64::from(final_reader.sample_count()), final_count);
        assert!(final_count > snapshot_count);
    }

    #[test]
    fn recorder_propagates_finalize_errors() {
        // The collector streams to a temporary sidecar and renames it onto the
        // destination at finish. A pre-existing directory at the destination
        // makes that rename fail, so finalization errors without leaving a
        // partial file or orphaned sidecar behind.
        let (_fixture, _stream, sampler) = attached_sampler();
        let temp = tempfile::tempdir().expect("Failed to create temp directory");
        let output = temp.path().join("profile.bin");
        std::fs::create_dir(&output).expect("Failed to create blocking directory");

        let collector = binary_collector(&sampler, &output);
        let recorder = Recorder::new(sampler, collector);

        let error = recorder
            .finish()
            .expect_err("Finalizing onto a directory should fail");
        assert_eq!(error.kind(), std::io::ErrorKind::IsADirectory);

        // The blocking directory survives and no temporary sidecar is left in
        // its parent.
        assert!(output.is_dir());
        let leftover: Vec<_> = temp
            .path()
            .read_dir()
            .expect("read temp dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .filter(|name| name != "profile.bin")
            .collect();
        assert!(
            leftover.is_empty(),
            "no sidecar should remain, found: {leftover:?}"
        );
    }
}

mod thread_status_api {
    use super::*;

    #[test]
    fn test_thread_status_from_bits() {
        // GIVEN
        let bits = ApiThreadStatus::HAS_GIL | ApiThreadStatus::ON_CPU;

        // WHEN
        let status = ApiThreadStatus::from_bits(bits);

        // THEN
        assert!(status.has_gil());
        assert!(status.is_on_cpu());
        assert!(!status.is_unknown());
        assert!(!status.has_exception());
    }

    #[test]
    fn test_thread_status_methods() {
        // GIVEN
        let bits = ApiThreadStatus::HAS_GIL
            | ApiThreadStatus::ON_CPU
            | ApiThreadStatus::HAS_EXCEPTION
            | ApiThreadStatus::IN_GC;

        // WHEN
        let status = ApiThreadStatus::from_bits(bits);

        // THEN
        assert!(status.has_gil());
        assert!(status.is_on_cpu());
        assert!(status.has_exception());
        assert!(status.in_gc());
        assert!(!status.is_unknown());
        assert!(!status.gil_requested());
        assert_eq!(status.bits(), 0x33);
    }

    #[test]
    fn test_thread_status_display() {
        // GIVEN
        let status = ApiThreadStatus::from_bits(ApiThreadStatus::HAS_GIL | ApiThreadStatus::ON_CPU);
        let idle = ApiThreadStatus::from_bits(0);
        let gc_status = ApiThreadStatus::from_bits(ApiThreadStatus::IN_GC);
        let combined = ApiThreadStatus::from_bits(
            ApiThreadStatus::HAS_GIL | ApiThreadStatus::ON_CPU | ApiThreadStatus::IN_GC,
        );

        // WHEN
        let display = format!("{status}");
        let idle_display = format!("{idle}");
        let gc_display = format!("{gc_status}");
        let combined_display = format!("{combined}");

        // THEN
        assert!(display.contains("GIL"));
        assert!(display.contains("CPU"));
        assert_eq!(idle_display, "[IDLE]");
        assert!(gc_display.contains("GC"));
        assert!(combined_display.contains("GIL"));
        assert!(combined_display.contains("CPU"));
        assert!(combined_display.contains("GC"));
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
        let is_python = frame.is_python();
        let is_native = frame.is_native();
        let func_name = frame.func_name();
        let file_name = frame.file_name();
        let line = frame.line();
        let end_line = frame.end_line();
        let column = frame.column();
        let end_column = frame.end_column();
        let opcode = frame.opcode();

        // THEN
        assert!(is_python);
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
        let is_python = frame.is_python();
        let is_native = frame.is_native();
        let func_name = frame.func_name();
        let file_name = frame.file_name();
        let line = frame.line();
        let end_line = frame.end_line();
        let column = frame.column();
        let end_column = frame.end_column();
        let opcode = frame.opcode();

        // THEN
        assert!(!is_python);
        assert!(is_native);
        assert_eq!(func_name, "malloc");
        assert_eq!(file_name, "/lib/libc.so.6");
        assert_eq!(line, Some(123));
        assert_eq!(end_line, None);
        assert_eq!(column, None);
        assert_eq!(end_column, None);
        assert_eq!(opcode, None);
    }

    #[test]
    fn test_frame_display() {
        // GIVEN
        let py_frame = Frame::Python {
            function: Rc::from("foo"),
            file: Rc::from("/path/to/test.py"),
            line: 42,
            end_line: -1,
            column: -1,
            end_column: -1,
            opcode: None,
        };
        let native_frame = Frame::Native {
            function: Rc::from("malloc"),
            module: Rc::from("/lib/libc.so.6"),
            line: None,
        };
        let native_with_line = Frame::Native {
            function: Rc::from("free"),
            module: Rc::from("/lib/libc.so.6"),
            line: Some(100),
        };

        // WHEN
        let py_display = format!("{py_frame}");
        let native_display = format!("{native_frame}");
        let native_line_display = format!("{native_with_line}");

        // THEN
        assert_eq!(py_display, "foo (test.py:42)");
        assert_eq!(native_display, "malloc [libc.so.6]");
        assert_eq!(native_line_display, "free [libc.so.6:100]");
    }
}

mod stack_trace_api {
    use super::*;

    #[test]
    fn test_stack_trace_methods() {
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
            Sampler::attach(fixture.pid()).map_err(|e| e.to_string())
        })
        .expect("Failed to attach");

        // WHEN
        let trace = sampler.sample().expect("Sample failed");
        let is_empty = trace.is_empty();
        let len = trace.len();
        let iter_count = trace.threads().iter().count();
        let threads = trace.threads();
        let display = format!("{trace}");
        let collapsed = trace.to_collapsed();

        // THEN
        assert!(!is_empty);
        assert!(len > 0);
        assert_eq!(iter_count, len);
        assert_eq!(threads.len(), len);
        assert!(display.contains("StackTrace"));
        assert!(!collapsed.is_empty());
    }
}

mod thread_api {
    use super::*;

    #[test]
    fn test_thread_methods() {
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
            Sampler::attach(fixture.pid()).map_err(|e| e.to_string())
        })
        .expect("Failed to attach");
        let trace = sampler.sample().expect("Sample failed");

        // WHEN
        let thread = trace
            .threads()
            .first()
            .expect("Should have at least one thread");
        let id = thread.id();
        let _status = thread.status();
        let frames = thread.frames();
        let is_empty = thread.is_empty();
        let len = thread.len();
        let collapsed = thread.to_collapsed();
        let display = format!("{thread}");

        // THEN
        assert!(id > 0);
        assert!(!frames.is_empty());
        assert!(!is_empty);
        assert_eq!(len, frames.len());
        assert!(!collapsed.is_empty());
        assert!(display.contains("Thread"));
    }
}

mod convenience_functions {
    use super::*;

    #[test]
    fn test_sample_function() {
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
            sample(fixture.pid()).map_err(|e| e.to_string())
        });

        // THEN
        assert!(result.is_ok(), "sample() should succeed");
        let trace = result.unwrap();
        assert!(!trace.is_empty());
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

    #[test]
    fn test_is_prerelease_version() {
        // GIVEN
        let alpha_version = 0x030D_00A0; // 3.13.0a0
        let beta_version = 0x030D_00B0; // 3.13.0b0
        let rc_version = 0x030D_00C0; // 3.13.0rc0
        let final_version = 0x030D_00F0; // 3.13.0 final
        let final_patch_version = 0x030D_01F0; // 3.13.1 final

        // WHEN
        let alpha_is_prerelease = is_prerelease_version(alpha_version);
        let beta_is_prerelease = is_prerelease_version(beta_version);
        let rc_is_prerelease = is_prerelease_version(rc_version);
        let final_is_prerelease = is_prerelease_version(final_version);
        let final_patch_is_prerelease = is_prerelease_version(final_patch_version);

        // THEN
        assert!(alpha_is_prerelease);
        assert!(beta_is_prerelease);
        assert!(rc_is_prerelease);
        assert!(!final_is_prerelease);
        assert!(!final_patch_is_prerelease);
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
            Sampler::attach(fixture.pid()).map_err(|e| e.to_string())
        })
        .expect("Failed to attach");

        // WHEN / THEN
        for i in 0..5 {
            let trace = sampler
                .sample()
                .unwrap_or_else(|_| panic!("Sample {i} failed"));
            assert!(!trace.is_empty(), "Sample {i} should have threads");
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

    fn extract_expected_subsequence(
        frames: &[Frame],
        expected: &[ExpectedFrame],
    ) -> Option<Vec<Frame>> {
        let mut matched = Vec::with_capacity(expected.len());
        let mut next = 0;

        for frame in frames {
            let expected_frame = expected.get(next)?;
            if frame.func_name() == expected_frame.function
                && frame.is_native() == expected_frame.is_native
            {
                matched.push(frame.clone());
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
        assert!(frame.is_python(), "Expected Python frame, got {:?}", frame);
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

    fn assert_single_thread_hybrid_frames(fixture: &PythonRustHybridFixture, frames: &[Frame]) {
        let markers = fixture.source_markers();
        assert_eq!(frames.len(), EXPECTED_SINGLE_THREAD_HYBRID_STACK.len());
        assert_eq!(
            frames.iter().map(Frame::func_name).collect::<Vec<_>>(),
            EXPECTED_SINGLE_THREAD_HYBRID_STACK
                .iter()
                .map(|frame| frame.function)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            frames.iter().map(Frame::is_native).collect::<Vec<_>>(),
            EXPECTED_SINGLE_THREAD_HYBRID_STACK
                .iter()
                .map(|frame| frame.is_native)
                .collect::<Vec<_>>()
        );

        assert_native_frame_metadata(
            &frames[0],
            fixture.library_file_name(),
            LineExpectation::Range(markers.rust_leaf_line_range),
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
            LineExpectation::Range(LineRange {
                start: markers.rust_middle_line.saturating_sub(1),
                end: markers.rust_middle_line,
            }),
        );
        assert_native_frame_metadata(
            &frames[3],
            fixture.library_file_name(),
            LineExpectation::Range(LineRange {
                start: markers.rust_entry_line.saturating_sub(1),
                end: markers.rust_entry_line,
            }),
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

    fn assert_mixed_thread_hybrid_frames(fixture: &PythonRustHybridFixture, frames: &[Frame]) {
        let markers = fixture.source_markers();
        assert_eq!(frames.len(), EXPECTED_MIXED_THREAD_HYBRID_STACK.len());
        assert_eq!(
            frames.iter().map(Frame::func_name).collect::<Vec<_>>(),
            EXPECTED_MIXED_THREAD_HYBRID_STACK
                .iter()
                .map(|frame| frame.function)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            frames.iter().map(Frame::is_native).collect::<Vec<_>>(),
            EXPECTED_MIXED_THREAD_HYBRID_STACK
                .iter()
                .map(|frame| frame.is_native)
                .collect::<Vec<_>>()
        );

        assert_native_frame_metadata(
            &frames[0],
            fixture.library_file_name(),
            LineExpectation::Range(markers.rust_leaf_line_range),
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
            LineExpectation::Range(LineRange {
                start: markers.rust_middle_line.saturating_sub(1),
                end: markers.rust_middle_line,
            }),
        );
        assert_native_frame_metadata(
            &frames[3],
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
                frame.is_python()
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
            Sampler::builder()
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
        assert!(!trace.is_empty(), "Should have at least one thread");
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
            Sampler::builder()
                .native()
                .attach(fixture.pid())
                .map_err(|e| e.to_string())
        })
        .expect("Failed to attach with native mode");

        // WHEN
        let matched_frames = retry_with_backoff(MAX_TRIES, || {
            let trace = sampler.sample().map_err(|e| e.to_string())?;
            trace
                .threads()
                .iter()
                .find_map(|thread| {
                    extract_expected_subsequence(
                        thread.frames(),
                        EXPECTED_SINGLE_THREAD_HYBRID_STACK,
                    )
                })
                .ok_or_else(|| "Expected Python/Rust hybrid frame order not found".to_string())
        })
        .expect("Failed to sample expected Python/Rust hybrid stack");

        // THEN
        assert_single_thread_hybrid_frames(&fixture, &matched_frames);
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
            Sampler::builder()
                .native()
                .attach(fixture.pid())
                .map_err(|e| e.to_string())
        })
        .expect("Failed to attach with native mode");

        // WHEN
        let module_line = fixture
            .module_line()
            .expect("mixed-thread fixture should have module line");
        let (hybrid_frames, main_thread_frames) = retry_with_backoff(MAX_TRIES, || {
            let trace = sampler.sample().map_err(|e| e.to_string())?;
            let hybrid_frames = trace.threads().iter().find_map(|thread| {
                extract_expected_subsequence(thread.frames(), EXPECTED_MIXED_THREAD_HYBRID_STACK)
            });
            let main_thread_frames = trace.threads().iter().find_map(|thread| {
                let frames = thread.frames();
                frames
                    .iter()
                    .any(|frame| {
                        frame.is_python()
                            && frame.func_name() == "<module>"
                            && frame.file_name() == fixture.script_path().to_string_lossy()
                            && frame.line() == Some(module_line as i32)
                    })
                    .then(|| frames.to_vec())
            });
            hybrid_frames
                .zip(main_thread_frames)
                .ok_or_else(|| "Expected mixed hybrid/main thread shapes not found".to_string())
        })
        .expect("Failed to sample expected mixed-thread Python/Rust hybrid stacks");

        // THEN
        assert_mixed_thread_hybrid_frames(&fixture, &hybrid_frames);
        assert_mixed_main_thread(&fixture, &main_thread_frames);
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
            Sampler::attach(fixture.pid()).map_err(|e| e.to_string())
        })
        .expect("attach should skip the uninitialised duplicate and find the live runtime");

        let trace = sampler
            .sample()
            .expect("sampling the live runtime should succeed");
        assert!(!trace.is_empty(), "expected at least one thread");
    }
}

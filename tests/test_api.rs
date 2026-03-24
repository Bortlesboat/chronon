//! API tests for the chronon public API surface.

pub mod common;

use std::time::Duration;

use chronon::ApiThreadStatus;
use chronon::{is_prerelease_version, is_python_process};
use chronon::{sample, Frame, ProfilingMode, Sampler, SamplerError, SamplingMode};

pub use common::{
    accept_with_timeout, create_server_socket_ephemeral, wait_for_signal, PythonFixture,
};

const MAX_TRIES: usize = 10;
const INITIAL_BACKOFF: Duration = Duration::from_millis(50);
const MAX_BACKOFF: Duration = Duration::from_secs(1);

/// Retry a fallible operation with exponential backoff.
fn retry_with_backoff<T, E, F>(max_tries: usize, mut f: F) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
{
    let mut delay = INITIAL_BACKOFF;
    for attempt in 0..max_tries {
        match f() {
            Ok(val) => return Ok(val),
            Err(e) if attempt == max_tries - 1 => return Err(e),
            Err(_) => {
                std::thread::sleep(delay);
                delay = std::cmp::min(delay * 2, MAX_BACKOFF);
            }
        }
    }
    unreachable!()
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

    /// Test that native+blocking is not allowed
    #[test]
    fn test_native_blocking_conflict() {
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
        assert!(result.is_err(), "native + blocking should error");
        if let Err(err) = result {
            let msg = format!("{err}");
            assert!(
                msg.contains("native") || msg.contains("blocking"),
                "Error should mention native or blocking: {msg}"
            );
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

mod sampling_mode {
    use super::*;

    #[test]
    fn test_sampling_mode_to_profiling_mode() {
        // WHEN
        let all_mode = ProfilingMode::from(SamplingMode::All);
        let cpu_mode = ProfilingMode::from(SamplingMode::CpuOnly);
        let gil_mode = ProfilingMode::from(SamplingMode::GilOnly);
        let exception_mode = ProfilingMode::from(SamplingMode::Exception);

        // THEN
        assert_eq!(all_mode, ProfilingMode::Wall);
        assert_eq!(cpu_mode, ProfilingMode::Cpu);
        assert_eq!(gil_mode, ProfilingMode::Gil);
        assert_eq!(exception_mode, ProfilingMode::Exception);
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
        let iter_count = trace.iter().count();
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
        let permission_err = SamplerError::PermissionDenied("test permission".to_string());
        let attach_err = SamplerError::Attach("test attach".to_string());
        let sample_err = SamplerError::Sample {
            message: "test sample".to_string(),
            kind: None,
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
            if is_python_process(fixture.pid()) {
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

    #[test]
    fn test_multiple_samples_without_cache() {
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
                .no_cache()
                .attach(fixture.pid())
                .map_err(|e| e.to_string())
        })
        .expect("Failed to attach");

        // WHEN / THEN
        for i in 0..3 {
            let trace = sampler
                .sample()
                .unwrap_or_else(|_| panic!("Sample {i} failed"));
            assert!(!trace.is_empty(), "Sample {i} should have threads");
        }
    }
}

mod native_mode {
    use super::*;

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
}

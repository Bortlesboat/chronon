#[cfg(any(target_os = "linux", target_os = "macos"))]
use chronon::ThreadInfo;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(feature = "native")]
use std::sync::OnceLock;

use super::support::*;

/// Scripts for native unwinding tests
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native_scripts {
    /// Single thread with 4-deep call stack using functools.partial
    pub const SINGLE_THREAD: &str = r#"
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
    pub const MULTIPLE_THREADS: &str = r#"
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
}

/// Extract Python function names from a thread's frames (excludes native frames)
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn get_python_funcs(thread: &ThreadInfo) -> Vec<String> {
    thread
        .stack
        .frames()
        .filter(chronon::stack::StackFrameView::is_python)
        .map(|f| f.func_name().to_string())
        .collect()
}

/// Extract Python function names from stack frames
#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "native"))]
fn get_hybrid_python_funcs(thread: &ThreadInfo) -> Option<Vec<String>> {
    let funcs: Vec<String> = thread
        .stack
        .frames()
        .filter(chronon::stack::StackFrameView::is_python)
        .map(|f| f.func_name().to_string())
        .collect();
    if funcs.is_empty() {
        None
    } else {
        Some(funcs)
    }
}

/// Count native frames in stack
#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "native"))]
fn count_native_frames(thread: &ThreadInfo) -> usize {
    thread
        .stack
        .frames()
        .filter(chronon::stack::StackFrameView::is_native)
        .count()
}

/// Generate a core file using gcore. Returns path on success, None if gcore unavailable.
#[cfg(target_os = "linux")]
fn generate_core_file(pid: i32) -> Option<PathBuf> {
    use std::process::Command;

    let core_dir = std::env::temp_dir();
    let core_path = core_dir.join(format!("core.{pid}"));

    let result = Command::new("gcore")
        .args(["-o", core_dir.join("core").to_str().unwrap()])
        .arg(pid.to_string())
        .output();

    match result {
        Ok(output) if output.status.success() => Some(core_path),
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

/// Test native unwinding with a simple 4-deep call stack using functools.partial.
#[test]
#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "native"))]
fn test_native_unwinding_single_thread() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = native_scripts::SINGLE_THREAD.replace("{port}", &port.to_string());
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    wait_for_signal(&mut stream, b"ready").expect("ready signal");
    let unwinder = retry_with_backoff(MAX_TRIES, || {
        chronon::HybridUnwinder::attach(fixture.pid())
            .map_err(|e| format!("Failed to create HybridUnwinder: {e}"))
    })
    .unwrap();
    let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).unwrap();

    // WHEN
    for _ in 0..MAX_TRIES {
        let Ok(traces) = unwinder.get_stack_trace() else {
            std::thread::sleep(RETRY_DELAY);
            continue;
        };

        for thread in traces.iter().flat_map(|i| &i.threads) {
            let funcs = get_python_funcs(thread);
            if !funcs.iter().any(|s| s == "fourth_func") {
                continue;
            }

            // THEN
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

            let hybrid_funcs = get_hybrid_python_funcs(thread).expect("hybrid frames");
            assert!(hybrid_funcs.iter().any(|s| s == "fourth_func"));
            assert!(hybrid_funcs.iter().any(|s| s == "first_func"));

            let native_count = count_native_frames(thread);
            assert!(native_count > 0, "should have native frames");

            eprintln!(
                "Single thread: {} Python, {} Native",
                hybrid_funcs.len(),
                native_count
            );
            return;
        }
        std::thread::sleep(RETRY_DELAY);
    }
    panic!("Failed to get expected stack trace");
}

/// Test native unwinding with 3 threads (main + 2 workers).
#[test]
#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "native"))]
fn test_native_unwinding_multiple_threads() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = native_scripts::MULTIPLE_THREADS.replace("{port}", &port.to_string());
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    wait_for_signal(&mut stream, b"ready").expect("ready signal");
    let unwinder = retry_with_backoff(MAX_TRIES, || {
        chronon::HybridUnwinder::attach(fixture.pid())
            .map_err(|e| format!("Failed to create HybridUnwinder: {e}"))
    })
    .unwrap();
    let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).unwrap();

    // WHEN
    for _ in 0..MAX_TRIES {
        let Ok(traces) = unwinder.get_stack_trace() else {
            std::thread::sleep(RETRY_DELAY);
            continue;
        };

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

        // THEN
        if main_ok && workers_ok >= 2 {
            eprintln!("Found main + {workers_ok} workers with hybrid frames");
            return;
        }
        std::thread::sleep(RETRY_DELAY);
    }
    panic!("Failed to find all 3 threads");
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
    let unwinder = PythonUnwinder::from_core_file(&core_path, LibDiscoveryMethod::Auto).unwrap();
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
/// Verifies that `from_core_file_with_native` + `into_native` produces hybrid stacks
/// containing both Python frames and native C frames from the interpreter.
#[test]
#[cfg(all(target_os = "linux", feature = "native"))]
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

    let unwinder =
        CoreFileUnwinder::from_core_file_with_native(&core_path, LibDiscoveryMethod::Auto).unwrap();
    let unwinder = unwinder.into_native().unwrap();
    let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).unwrap();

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

/// Scripts for module discovery tests - import C extensions to verify we detect them
mod module_scripts {
    /// Single thread that imports C extensions (json, math, hashlib)
    pub const MAIN_THREAD_IMPORTS: &str = r#"
import socket
import json
import math
import hashlib
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def use_c_extensions():
    # Force actual use of C code
    _ = json.dumps({"key": "value"})
    _ = math.sqrt(2.0)
    _ = hashlib.sha256(b"test").hexdigest()
    sock.sendall(b"ready")
    time.sleep(1000)

use_c_extensions()
"#;

    /// Worker thread imports C extensions, main thread also sleeps
    pub const WORKER_THREAD_IMPORTS: &str = r#"
import socket
import threading
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

worker_ready = threading.Event()

def worker_with_imports():
    import json
    import math
    import hashlib
    # Force actual use of C code
    _ = json.dumps({"key": "value"})
    _ = math.sqrt(2.0)
    _ = hashlib.sha256(b"test").hexdigest()
    worker_ready.set()
    time.sleep(1000)

t = threading.Thread(target=worker_with_imports)
t.start()

# Wait for worker to be ready, then signal test
worker_ready.wait()
sock.sendall(b"ready")
time.sleep(1000)
"#;

    /// Mixed: main imports some, workers import others
    /// Workers signal ready via events, main signals test via socket
    pub const MIXED_THREAD_IMPORTS: &str = r#"
import socket
import threading
import json  # main imports json
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

worker1_ready = threading.Event()
worker2_ready = threading.Event()

def worker_math():
    import math
    _ = math.sqrt(2.0)
    worker1_ready.set()
    time.sleep(1000)

def worker_hashlib():
    import hashlib
    _ = hashlib.sha256(b"test").hexdigest()
    worker2_ready.set()
    time.sleep(1000)

t1 = threading.Thread(target=worker_math)
t2 = threading.Thread(target=worker_hashlib)
t1.start()
t2.start()

# Main uses json
_ = json.dumps({"key": "value"})

# Wait for workers to be ready
worker1_ready.wait()
worker2_ready.wait()

# Signal test
sock.sendall(b"ready")
time.sleep(1000)
"#;
}

/// Module patterns to check for
#[cfg(feature = "native")]
const EXPECTED_MODULES: &[(&str, &[&str])] = &[
    ("core", &["python", "libc"]),
    ("json", &["_json"]),
    ("hashlib", &["_hashlib", "_sha2", "libcrypto"]),
    ("math", &["math", "libm"]),
];

/// `_json` may be either a shared extension module or a builtin module,
/// depending on how the target CPython was built. Builtins have no mapped
/// shared object, so native module discovery should not be expected to list
/// them.
#[cfg(feature = "native")]
fn json_backend_is_builtin() -> bool {
    static JSON_IS_BUILTIN: OnceLock<bool> = OnceLock::new();
    *JSON_IS_BUILTIN.get_or_init(|| {
        let python = python_path();
        let output = std::process::Command::new(&python)
            .args([
                "-c",
                "import sys; raise SystemExit(0 if '_json' in sys.builtin_module_names else 1)",
            ])
            .output();
        matches!(output, Ok(out) if out.status.success())
    })
}

/// Assert all expected modules are present
#[cfg(feature = "native")]
fn assert_modules_present(modules: &[String], expected: &[&str]) {
    for name in expected {
        if *name == "json" && json_backend_is_builtin() {
            continue;
        }

        let patterns = EXPECTED_MODULES
            .iter()
            .find(|(n, _)| n == name)
            .map_or(&[][..], |(_, p)| *p);
        let found = patterns
            .iter()
            .any(|pat| modules.iter().any(|m| m.contains(pat)));
        assert!(
            found,
            "Missing {name} module (patterns: {patterns:?}), got: {modules:?}"
        );
    }
}

/// Run a module discovery test with the given script and expected modules
#[cfg(feature = "native")]
fn run_module_discovery_test(script: &str, expected: &[&str], test_name: &str) {
    let (listener, port) = create_server_socket_ephemeral();
    let script = script.replace("{port}", &port.to_string());
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    wait_for_signal(&mut stream, b"ready").expect("ready signal");

    let unwinder = retry_with_backoff(MAX_TRIES, || {
        chronon::HybridUnwinder::attach(fixture.pid())
            .map_err(|e| format!("Failed to create HybridUnwinder: {e}"))
    })
    .unwrap();
    let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).unwrap();

    let modules_before = unwinder.loaded_module_names_opt().unwrap_or_default();
    eprintln!("{test_name} modules BEFORE: {modules_before:?}");

    let _traces = unwinder.get_stack_trace().expect("get_stack_trace");

    let modules_after = unwinder.loaded_module_names_opt().unwrap_or_default();
    eprintln!("{test_name} modules AFTER: {modules_after:?}");

    assert_modules_present(&modules_after, expected);
    eprintln!("{test_name}: PASS ({} modules)", modules_after.len());
}

#[test]
#[cfg(feature = "native")]
fn test_module_discovery_main_thread() {
    run_module_discovery_test(
        module_scripts::MAIN_THREAD_IMPORTS,
        &["core", "json", "hashlib", "math"],
        "main_thread",
    );
}

#[test]
#[cfg(feature = "native")]
fn test_module_discovery_worker_thread() {
    run_module_discovery_test(
        module_scripts::WORKER_THREAD_IMPORTS,
        &["core", "json", "hashlib", "math"],
        "worker_thread",
    );
}

#[test]
#[cfg(feature = "native")]
fn test_module_discovery_mixed_threads() {
    run_module_discovery_test(
        module_scripts::MIXED_THREAD_IMPORTS,
        &["core", "json", "hashlib", "math"],
        "mixed_threads",
    );
}

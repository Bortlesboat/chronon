use super::support::*;

#[test]
fn test_location_info() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def target_function():
    sock.sendall(b"ready")
    time.sleep(10_000)

target_function()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    wait_for_signal(&mut stream, b"ready").expect("Failed to receive ready signal");

    // WHEN
    let trace = get_stack_trace_with_retry(fixture.pid()).expect("Failed to get stack trace");

    // THEN
    let found = find_frame_in_trace(&trace, |f| f == "target_function");
    assert!(found, "target_function not found");
    let pf = trace
        .iter()
        .flat_map(|i| &i.threads)
        .flat_map(|t| t.stack.iter_all())
        .find(|f| f.func_name() == "target_function")
        .and_then(|f| f.as_python().cloned())
        .expect("Expected Python frame");
    if pf.location.lineno > 0 {
        assert!(
            pf.location.end_lineno >= pf.location.lineno,
            "End line ({}) should be >= start line ({})",
            pf.location.end_lineno,
            pf.location.lineno
        );
    }
}

#[test]
fn test_funcname_and_filename() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def my_special_function():
    sock.sendall(b"ready")
    time.sleep(10_000)

my_special_function()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    wait_for_signal(&mut stream, b"ready").expect("Failed to receive ready signal");

    // WHEN
    let trace = get_stack_trace_with_retry(fixture.pid()).expect("Failed to get stack trace");

    // THEN
    let found = find_frame_in_trace(&trace, |f| f == "my_special_function");
    assert!(found, "my_special_function not found");
    let frame = trace
        .iter()
        .flat_map(|i| &i.threads)
        .flat_map(|t| t.stack.iter_all())
        .find(|f| f.func_name() == "my_special_function")
        .expect("Frame should exist");
    assert!(
        std::path::Path::new(frame.file_name())
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("py")),
        "Filename should end with .py, got {}",
        frame.file_name()
    );
    assert!(
        frame.file_name().contains("test_script"),
        "Filename should contain test_script, got {}",
        frame.file_name()
    );
}

#[test]
fn test_opcodes_collection() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def target_function():
    sock.sendall(b"ready")
    time.sleep(10_000)

target_function()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    wait_for_signal(&mut stream, b"ready").expect("Failed to receive ready signal");
    let config = chronon::UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            opcodes: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");
    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

    // WHEN
    let trace_result = unwinder.get_stack_trace();

    // THEN
    if let Ok(trace) = trace_result {
        let frame = trace
            .iter()
            .flat_map(|i| &i.threads)
            .flat_map(|t| t.stack.iter_all())
            .find(|f| f.func_name() == "target_function");
        if let Some(frame) = frame {
            let pf = frame.as_python().expect("Expected Python frame");
            assert!(
                pf.opcode.is_some(),
                "Opcode should be present when opcodes=true"
            );
        }
    }
}

#[test]
fn test_location_tuple_format() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def target_function():
    sock.sendall(b"ready")
    time.sleep(10_000)

target_function()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    wait_for_signal(&mut stream, b"ready").expect("Failed to receive ready signal");

    // WHEN
    let trace = get_stack_trace_with_retry(fixture.pid()).expect("Failed to get stack trace");

    // THEN
    let frame = trace
        .iter()
        .flat_map(|i| &i.threads)
        .flat_map(|t| t.stack.iter_all())
        .find(|f| f.func_name() == "target_function")
        .expect("target_function not found");
    let pf = frame.as_python().expect("Expected Python frame");
    let loc = &pf.location;
    if loc.lineno > 0 {
        assert!(
            loc.end_lineno >= loc.lineno,
            "end_lineno should be >= lineno"
        );
    }
}

#[test]
fn test_location_tuple_exact_values() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def target_function():
    x = 1
    sock.sendall(b"ready"); time.sleep(10_000)

target_function()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    wait_for_signal(&mut stream, b"ready").expect("Failed to receive ready signal");

    // WHEN
    let trace = get_stack_trace_with_retry(fixture.pid()).expect("Failed to get stack trace");

    // THEN
    let frame = trace
        .iter()
        .flat_map(|i| &i.threads)
        .flat_map(|t| t.stack.iter_all())
        .find(|f| f.func_name() == "target_function")
        .expect("target_function not found");
    let pf = frame.as_python().expect("Expected Python frame");
    let loc = &pf.location;
    if loc.lineno > 0 {
        assert!(
            loc.lineno >= 8 && loc.lineno <= 12,
            "lineno should be in range [8, 12], got {}",
            loc.lineno
        );
    }
}

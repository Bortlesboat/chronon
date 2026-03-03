use super::support::*;

fn assert_bytes_ascii(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");

    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");
    assert!(local.contains("Hello world"), "got {local}");
    assert!(arg.contains("Hello world"), "got {arg}");
}

fn assert_bytes_binary(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");

    assert_eq!(
        binding_value(first, "the_local").expect("the_local missing"),
        "b\"\\xff\""
    );
    assert_eq!(
        binding_value(second, "the_argument").expect("the_argument missing"),
        "b\"\\xff\""
    );
}

#[test]
fn test_bytes_ascii_local_and_argument_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    the_local = b"Hello world"
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    assert_bytes_ascii(run_script_and_get_locals(script, true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_bytes_ascii_local_and_argument_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    the_local = b"Hello world"
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let Some(threads) = run_script_and_get_locals_for_core(script, true) else {
        eprintln!("Skipping bytes ascii core test: gcore unavailable");
        return;
    };
    assert_bytes_ascii(threads);
}

#[test]
fn test_bytes_binary_local_and_argument_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    the_local = b"\xFF"
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    assert_bytes_binary(run_script_and_get_locals(script, true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_bytes_binary_local_and_argument_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    the_local = b"\xFF"
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let Some(threads) = run_script_and_get_locals_for_core(script, true) else {
        eprintln!("Skipping bytes binary core test: gcore unavailable");
        return;
    };
    assert_bytes_binary(threads);
}

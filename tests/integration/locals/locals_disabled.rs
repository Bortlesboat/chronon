use super::support::*;

#[test]
fn test_locals_not_resolved_when_disabled_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    the_local = "the_local"
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let threads = run_script_and_get_locals(script, false);
    assert_no_locals(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_locals_not_resolved_when_disabled_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    the_local = "the_local"
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;

    let Some(threads) = run_script_and_get_locals_for_core(script, false) else {
        eprintln!("Skipping locals disabled core test: gcore unavailable");
        return;
    };
    assert_no_locals(threads);
}

fn assert_no_locals(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    for frame_map in threads {
        assert!(
            frame_map.values().all(|bindings| bindings.is_empty()),
            "locals bindings should be empty when locals are disabled: {frame_map:?}"
        );
    }
}

use super::support::*;

#[test]
fn test_dict_literal_local_and_argument_process() {
    let threads = run_script_and_get_locals(
        &simple_roundtrip_script("{1: 2, 3: 4, \"Hello\": 3.14, (1, 2): [3, 4]}"),
        true,
    );
    assert_dict_literal(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_dict_literal_local_and_argument_core() {
    let Some(threads) = run_script_and_get_locals_for_core(
        &simple_roundtrip_script("{1: 2, 3: 4, \"Hello\": 3.14, (1, 2): [3, 4]}"),
        true,
    ) else {
        eprintln!("Skipping dict literal core test: gcore unavailable");
        return;
    };
    assert_dict_literal(threads);
}

#[test]
fn test_split_dict_local_and_argument_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

class A:
    def __init__(self, x, y):
        self.x = x
        self.y = y

a = A(1, "barbaridad")

def first_func():
    the_local = a.__dict__
    second_func(a.__dict__)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    assert_split_dict(run_script_and_get_locals(script, true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_split_dict_local_and_argument_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

class A:
    def __init__(self, x, y):
        self.x = x
        self.y = y

a = A(1, "barbaridad")

def first_func():
    the_local = a.__dict__
    second_func(a.__dict__)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let Some(threads) = run_script_and_get_locals_for_core(script, true) else {
        eprintln!("Skipping split dict core test: gcore unavailable");
        return;
    };
    assert_split_dict(threads);
}

#[test]
fn test_dict_with_dummy_entries_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    some_dict = {x:x for x in range(10)}
    del some_dict[0]
    del some_dict[1]
    del some_dict[2]
    some_dict[1] = 42
    the_local = some_dict
    second_func(some_dict)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    assert_dict_with_dummy_entries(run_script_and_get_locals(script, true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_dict_with_dummy_entries_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    some_dict = {x:x for x in range(10)}
    del some_dict[0]
    del some_dict[1]
    del some_dict[2]
    some_dict[1] = 42
    the_local = some_dict
    second_func(some_dict)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let Some(threads) = run_script_and_get_locals_for_core(script, true) else {
        eprintln!("Skipping dict with dummy entries core test: gcore unavailable");
        return;
    };
    assert_dict_with_dummy_entries(threads);
}

#[test]
fn test_split_dict_deleted_entry_skipped_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

class A:
    def __init__(self):
        self.x = 1
        self.y = 2

a = A()
del a.y

def first_func():
    the_local = a.__dict__
    second_func(a.__dict__)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    assert_split_dict_deleted_entry_skipped(run_script_and_get_locals(script, true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_split_dict_deleted_entry_skipped_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

class A:
    def __init__(self):
        self.x = 1
        self.y = 2

a = A()
del a.y

def first_func():
    the_local = a.__dict__
    second_func(a.__dict__)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let Some(threads) = run_script_and_get_locals_for_core(script, true) else {
        eprintln!("Skipping split dict deleted-entry core test: gcore unavailable");
        return;
    };
    assert_split_dict_deleted_entry_skipped(threads);
}

#[test]
fn test_general_dict_deleted_entry_skipped_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    d = {(1, 2): "a", (3, 4): "b"}
    del d[(1, 2)]
    d[(5, 6)] = "c"
    the_local = d
    second_func(d)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    assert_general_dict_deleted_entry_skipped(run_script_and_get_locals(script, true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_general_dict_deleted_entry_skipped_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    d = {(1, 2): "a", (3, 4): "b"}
    del d[(1, 2)]
    d[(5, 6)] = "c"
    the_local = d
    second_func(d)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let Some(threads) = run_script_and_get_locals_for_core(script, true) else {
        eprintln!("Skipping general dict deleted-entry core test: gcore unavailable");
        return;
    };
    assert_general_dict_deleted_entry_skipped(threads);
}

fn assert_dict_literal(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");

    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");
    assert!(local.contains("{1: 2"), "got {local}");
    assert!(arg.contains("{1: 2"), "got {arg}");
}

fn assert_split_dict(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");

    assert!(
        local.contains("\"x\": 1"),
        "split dict missing x in {local}"
    );
    assert!(
        local.contains("\"y\": \"barbaridad\""),
        "split dict missing y in {local}"
    );
    assert!(
        arg.contains("\"x\": 1"),
        "split dict arg missing x in {arg}"
    );
    assert!(
        arg.contains("\"y\": \"barbaridad\""),
        "split dict arg missing y in {arg}"
    );
}

fn assert_dict_with_dummy_entries(
    threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>,
) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");

    assert!(local.contains("1: 42"), "missing updated key in {local}");
    assert!(!local.contains("0: 0"), "contains deleted key in {local}");
    assert!(
        arg.contains("1: 42"),
        "argument missing updated key in {arg}"
    );
}

fn assert_split_dict_deleted_entry_skipped(
    threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>,
) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");

    assert!(
        local.contains("\"x\": 1"),
        "split dict missing x in {local}"
    );
    assert!(!local.contains("\"y\""), "deleted y leaked in {local}");
    assert!(
        arg.contains("\"x\": 1"),
        "split dict arg missing x in {arg}"
    );
    assert!(!arg.contains("\"y\""), "deleted y leaked in {arg}");
}

fn assert_general_dict_deleted_entry_skipped(
    threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>,
) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");

    assert!(
        local.contains("(3, 4): \"b\""),
        "missing kept entry in {local}"
    );
    assert!(
        local.contains("(5, 6): \"c\""),
        "missing inserted entry in {local}"
    );
    assert!(
        !local.contains("None"),
        "deleted entry leaked as None in {local}"
    );

    assert!(arg.contains("(3, 4): \"b\""), "missing kept entry in {arg}");
    assert!(
        arg.contains("(5, 6): \"c\""),
        "missing inserted entry in {arg}"
    );
    assert!(
        !arg.contains("None"),
        "deleted entry leaked as None in {arg}"
    );
}

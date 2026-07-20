use super::support::*;

#[test]
fn test_unicode_kind2_and_kind4_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    euro = "€" * 80
    smile = "😀" * 80
    the_local = (euro, smile)
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    assert_unicode_kinds(run_script_and_get_locals(script, true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_unicode_kind2_and_kind4_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    euro = "€" * 80
    smile = "😀" * 80
    the_local = (euro, smile)
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let Some(threads) = run_script_and_get_locals_for_core(script, true) else {
        eprintln!("Skipping unicode kind core test: gcore unavailable");
        return;
    };
    assert_unicode_kinds(threads);
}

#[test]
fn test_bytes_truncation_process() {
    let threads = run_script_and_get_locals(&simple_roundtrip_script("b\"A\" * 500"), true);
    assert_bytes_truncation(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_bytes_truncation_core() {
    let Some(threads) =
        run_script_and_get_locals_for_core(&simple_roundtrip_script("b\"A\" * 500"), true)
    else {
        eprintln!("Skipping bytes truncation core test: gcore unavailable");
        return;
    };
    assert_bytes_truncation(threads);
}

#[test]
fn test_big_int_overflow_process() {
    let threads = run_script_and_get_locals(&simple_roundtrip_script("10 ** 200"), true);
    assert_big_int_overflow(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_big_int_overflow_core() {
    let Some(threads) =
        run_script_and_get_locals_for_core(&simple_roundtrip_script("10 ** 200"), true)
    else {
        eprintln!("Skipping big int overflow core test: gcore unavailable");
        return;
    };
    assert_big_int_overflow(threads);
}

#[test]
fn test_float_nan_and_inf_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    the_local = (float("nan"), float("inf"), float("-inf"))
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    assert_float_specials(run_script_and_get_locals(script, true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_float_nan_and_inf_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    the_local = (float("nan"), float("inf"), float("-inf"))
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let Some(threads) = run_script_and_get_locals_for_core(script, true) else {
        eprintln!("Skipping float specials core test: gcore unavailable");
        return;
    };
    assert_float_specials(threads);
}

#[test]
fn test_range_and_slice_process() {
    let threads = run_script_and_get_locals(
        &simple_roundtrip_script("(range(0, 10**9, 3), slice(1, 10, 2))"),
        true,
    );
    assert_range_and_slice(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_range_and_slice_core() {
    let Some(threads) = run_script_and_get_locals_for_core(
        &simple_roundtrip_script("(range(0, 10**9, 3), slice(1, 10, 2))"),
        true,
    ) else {
        eprintln!("Skipping range/slice core test: gcore unavailable");
        return;
    };
    assert_range_and_slice(threads);
}

#[test]
fn test_memoryview_and_bytearray_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    mv = memoryview(b"abcdef")[1:4]
    ba = bytearray(b"\x00\xffabc")
    the_local = (mv, ba)
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    assert_generic_object_reprs(run_script_and_get_locals(script, true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_memoryview_and_bytearray_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    mv = memoryview(b"abcdef")[1:4]
    ba = bytearray(b"\x00\xffabc")
    the_local = (mv, ba)
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let Some(threads) = run_script_and_get_locals_for_core(script, true) else {
        eprintln!("Skipping memoryview/bytearray core test: gcore unavailable");
        return;
    };
    assert_generic_object_reprs(threads);
}

#[test]
fn test_set_tombstones_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    s = set(range(200))
    for i in range(150):
        s.discard(i)
    s.add(999)
    the_local = s
    second_func(s)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    assert_set_tombstones(run_script_and_get_locals(script, true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_set_tombstones_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    s = set(range(200))
    for i in range(150):
        s.discard(i)
    s.add(999)
    the_local = s
    second_func(s)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let Some(threads) = run_script_and_get_locals_for_core(script, true) else {
        eprintln!("Skipping set tombstones core test: gcore unavailable");
        return;
    };
    assert_set_tombstones(threads);
}

#[test]
fn test_recursive_containers_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    x = [1, 2]
    x.append(x)
    d = {"self": None}
    d["self"] = d
    the_local = (x, d)
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    assert_recursive_containers(run_script_and_get_locals(script, true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_recursive_containers_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    x = [1, 2]
    x.append(x)
    d = {"self": None}
    d["self"] = d
    the_local = (x, d)
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let Some(threads) = run_script_and_get_locals_for_core(script, true) else {
        eprintln!("Skipping recursive containers core test: gcore unavailable");
        return;
    };
    assert_recursive_containers(threads);
}

fn assert_unicode_kinds(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    assert!(local.contains('€'), "missing kind-2 char in {local}");
    assert!(local.contains('😀'), "missing kind-4 char in {local}");
}

fn assert_bytes_truncation(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    assert!(
        local.starts_with("b\""),
        "bytes should start with b\\\" in {local}"
    );
    assert!(
        local.contains("...(+"),
        "expected counted truncation marker in {local}"
    );
}

fn assert_big_int_overflow(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    assert!(
        local == "<?>" || local == "<UNRESOLVED BIG INT>" || local.len() > 19,
        "unexpected big-int rendering: {local}"
    );
}

fn assert_float_specials(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    let lower = local.to_ascii_lowercase();
    assert!(lower.contains("nan"), "expected nan in {local}");
    assert!(lower.contains("inf"), "expected inf in {local}");
}

fn assert_range_and_slice(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    assert!(
        local.contains("<range at 0x"),
        "expected range object repr in {local}"
    );
    assert!(
        local.contains("<slice at 0x"),
        "expected slice object repr in {local}"
    );
}

fn assert_generic_object_reprs(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    assert!(
        local.contains("memory")
            || local.contains("memoryview")
            || local.contains("bytearray")
            || local.contains("<"),
        "expected generic object repr markers in {local}"
    );
}

fn assert_set_tombstones(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    assert!(
        local == "set()" || local.starts_with('{'),
        "set rendering should be set() or {{...}}, got {local}"
    );
    assert!(!local.contains("None"), "unexpected None leaked in {local}");
}

fn assert_recursive_containers(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    assert!(
        local.contains("<recursion>") || local.contains("..."),
        "expected recursion/truncation marker in {local}"
    );
}

#[test]
fn test_verbose_recursive_container_terminates_via_cycle_guard() {
    // Verbose lifts the depth cap, so a self-referential container must be
    // stopped by the preview builder's cycle guard, not by a depth limit. The
    // walk must terminate and mark the back-edge as `<recursion>`.
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    x = [1, 2]
    x.append(x)
    the_local = x
    second_func(the_local)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let threads = run_script_and_get_frame_data_with_mode_and_frames(
        script,
        true,
        chronon::LocalRenderMode::Verbose,
        &["first_func"],
    );
    let local = frame_binding_full(&threads, &["first_func"], "first_func", "the_local");
    // Non-back-edge elements are present in full, and the cycle is broken with a
    // recursion sentinel rather than looping forever.
    assert!(
        local.contains("<recursion>"),
        "expected recursion marker in {local}"
    );
    assert!(
        local.starts_with("[1, 2"),
        "expected full leading elements in {local}"
    );
}

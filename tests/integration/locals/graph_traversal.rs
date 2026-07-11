use super::support::*;

#[test]
fn test_graph_output_limiting_across_large_values_process() {
    let cases = [
        "list(range(200))",
        "tuple(range(200))",
        "{x:x for x in range(200)}",
        "\"a\" * 800",
    ];

    for arg_expr in cases {
        assert_graph_output_limit(
            &build_script(arg_expr),
            run_script_and_get_locals(&build_script(arg_expr), true),
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn test_graph_output_limiting_across_large_values_core() {
    let cases = [
        "list(range(200))",
        "tuple(range(200))",
        "{x:x for x in range(200)}",
        "\"a\" * 800",
    ];

    for arg_expr in cases {
        let script = build_script(arg_expr);
        let Some(threads) = run_script_and_get_locals_for_core(&script, true) else {
            eprintln!("Skipping graph output limiting core test: gcore unavailable");
            return;
        };
        assert_graph_output_limit(&script, threads);
    }
}

#[test]
fn test_graph_container_rendering_avoids_placeholder_only_items_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

VAR = [(i, str(i), (i, i + 1), {"k": i}) for i in range(120)]

def first_func():
    the_local = VAR
    second_func(VAR)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    assert_graph_container_rendering(run_script_and_get_locals(script, true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_graph_container_rendering_avoids_placeholder_only_items_core() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

VAR = [(i, str(i), (i, i + 1), {"k": i}) for i in range(120)]

def first_func():
    the_local = VAR
    second_func(VAR)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let Some(threads) = run_script_and_get_locals_for_core(script, true) else {
        eprintln!("Skipping graph container core test: gcore unavailable");
        return;
    };
    assert_graph_container_rendering(threads);
}

fn build_script(arg_expr: &str) -> String {
    format!(
        r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {{port}}))

VAR = {arg_expr}

def first_func():
    the_local = VAR
    second_func(VAR)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#
    )
}

fn assert_graph_output_limit(
    _script: &str,
    threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>,
) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");

    assert!(
        local.chars().count() <= 256,
        "expected output cap <=256, got {} in {local}",
        local.chars().count()
    );
    assert!(
        arg.chars().count() <= 256,
        "expected output cap <=256, got {} in {arg}",
        arg.chars().count()
    );
    assert!(
        local.contains("..."),
        "expected truncation marker in {local}"
    );
    assert!(arg.contains("..."), "expected truncation marker in {arg}");
}

fn assert_graph_container_rendering(
    threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>,
) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");

    assert!(
        local.contains("(0, \"0\""),
        "expected concrete tuple entry in {local}"
    );
    assert!(
        !local.contains("(...)"),
        "placeholder-only tuple entries leaked: {local}"
    );
    assert!(
        local.contains("...(+"),
        "expected counted truncation marker in {local}"
    );
}

#[test]
fn test_depth_limited_container_shows_truncation_not_empty_process() {
    let script = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_func():
    nested = {"a": {"b": {"c": {"d": "real_value"}}}}
    second_func(nested)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#;
    let threads = run_script_and_get_locals(script, true);
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let local = binding_value(first, "nested").expect("nested missing");

    // A non-empty container at the depth limit must render the truncation marker,
    // not the empty-container marker — `{"a": {"b": {"c": {}}}}` would be
    // indistinguishable from an actually-empty inner dict.
    assert!(
        !local.contains("{}"),
        "depth-limited non-empty dict leaked as empty: {local}"
    );
    assert!(
        local.contains("..."),
        "depth-limited dict should show truncation marker: {local}"
    );
}

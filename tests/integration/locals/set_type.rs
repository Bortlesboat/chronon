use super::support::*;

#[test]
fn test_set_local_and_argument_process() {
    let threads = run_script_and_get_locals(&simple_roundtrip_script("{1}"), true);
    assert_set_locals(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_set_local_and_argument_core() {
    let Some(threads) = run_script_and_get_locals_for_core(&simple_roundtrip_script("{1}"), true)
    else {
        eprintln!("Skipping set core test: gcore unavailable");
        return;
    };
    assert_set_locals(threads);
}

#[test]
fn test_frozenset_local_and_argument_process() {
    let threads = run_script_and_get_locals(&simple_roundtrip_script("frozenset({1})"), true);
    assert_frozenset_locals(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_frozenset_local_and_argument_core() {
    let Some(threads) =
        run_script_and_get_locals_for_core(&simple_roundtrip_script("frozenset({1})"), true)
    else {
        eprintln!("Skipping frozenset core test: gcore unavailable");
        return;
    };
    assert_frozenset_locals(threads);
}

fn assert_set_locals(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");

    assert!(
        local == "set()" || local.starts_with('{'),
        "set local should render as set() or {{...}}, got {local}"
    );
    assert!(
        arg == "set()" || arg.starts_with('{'),
        "set arg should render as set() or {{...}}, got {arg}"
    );
}

fn assert_frozenset_locals(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");

    assert!(
        local.starts_with("frozenset("),
        "frozenset local should start with frozenset(...), got {local}"
    );
    assert!(
        arg.starts_with("frozenset("),
        "frozenset arg should start with frozenset(...), got {arg}"
    );
}

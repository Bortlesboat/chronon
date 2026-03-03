use super::support::*;

#[test]
fn test_tuple_local_and_argument_process() {
    let threads =
        run_script_and_get_locals(&simple_roundtrip_script("(1, 2, 3, (1, 2, [1]))"), true);
    assert_tuple_locals(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_tuple_local_and_argument_core() {
    let Some(threads) = run_script_and_get_locals_for_core(
        &simple_roundtrip_script("(1, 2, 3, (1, 2, [1]))"),
        true,
    ) else {
        eprintln!("Skipping tuple core test: gcore unavailable");
        return;
    };
    assert_tuple_locals(threads);
}

fn assert_tuple_locals(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");

    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");
    assert!(local.contains("(1, 2, 3"), "got {local}");
    assert!(arg.contains("(1, 2, 3"), "got {arg}");
}

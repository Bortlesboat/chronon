use super::support::*;

#[test]
fn test_string_local_and_argument_process() {
    let threads = run_script_and_get_locals(&simple_roundtrip_script("\"Hello world\""), true);
    assert_string_locals(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_string_local_and_argument_core() {
    let Some(threads) =
        run_script_and_get_locals_for_core(&simple_roundtrip_script("\"Hello world\""), true)
    else {
        eprintln!("Skipping string core test: gcore unavailable");
        return;
    };
    assert_string_locals(threads);
}

fn assert_string_locals(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");

    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");
    assert_eq!(local, "\"Hello world\"");
    assert_eq!(arg, "\"Hello world\"");
}

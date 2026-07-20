use super::support::*;

#[test]
fn test_list_local_and_argument_process() {
    let threads =
        run_script_and_get_locals(&simple_roundtrip_script("[1, 2, 3, [1, 2, [1]]]"), true);
    assert_list_locals(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_list_local_and_argument_core() {
    let Some(threads) = run_script_and_get_locals_for_core(
        &simple_roundtrip_script("[1, 2, 3, [1, 2, [1]]]"),
        true,
    ) else {
        eprintln!("Skipping list core test: gcore unavailable");
        return;
    };
    assert_list_locals(threads);
}

fn assert_list_locals(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");

    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");
    assert!(local.contains("[1, 2, 3"), "got {local}");
    assert!(arg.contains("[1, 2, 3"), "got {arg}");
}

#[test]
fn test_verbose_wide_list_is_not_truncated_process() {
    // 50 elements is well past the normal 16-item container cap; verbose must
    // capture every element with no `...(+N)` marker.
    let threads = run_script_and_get_frame_data_with_mode_and_frames(
        &simple_roundtrip_script("list(range(50))"),
        true,
        chronon::LocalRenderMode::Verbose,
        &["first_func"],
    );
    let local = frame_binding_full(&threads, &["first_func"], "first_func", "the_local");

    let expected = format!(
        "[{}]",
        (0..50)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    assert_eq!(
        local, expected,
        "expected full 50-element list, got {local}"
    );
    assert!(
        !local.contains("..."),
        "expected no truncation marker in verbose output: {local}"
    );
}

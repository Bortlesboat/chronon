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

#[test]
fn test_long_string_shows_counted_truncation_marker_process() {
    let threads = run_script_and_get_locals(&simple_roundtrip_script("\"A\" * 500"), true);
    assert_long_string_truncation(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_long_string_shows_counted_truncation_marker_core() {
    let Some(threads) =
        run_script_and_get_locals_for_core(&simple_roundtrip_script("\"A\" * 500"), true)
    else {
        eprintln!("Skipping long-string core test: gcore unavailable");
        return;
    };
    assert_long_string_truncation(threads);
}

fn assert_long_string_truncation(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let local = binding_value(first, "the_local").expect("the_local missing");
    // A 500-char string is capped at the value budget; the dropped codepoints
    // are reported as a counted `...(+N)` marker after the closing quote.
    assert!(
        local.starts_with("\"AAA"),
        "expected quoted string body in {local}"
    );
    assert!(
        local.contains("...(+"),
        "expected counted truncation marker in {local}"
    );
}

#[test]
fn test_verbose_long_string_is_not_truncated_process() {
    let threads = run_script_and_get_frame_data_with_mode_and_frames(
        &simple_roundtrip_script("\"A\" * 500"),
        true,
        chronon::LocalRenderMode::Verbose,
        &["first_func"],
    );
    assert_verbose_long_string_full(&threads);
}

fn assert_verbose_long_string_full(threads: &[LocalFrameDataByFunction]) {
    let local = frame_binding_full(threads, &["first_func"], "first_func", "the_local");
    // Verbose captures the whole 500-char string: the full body is present and
    // there is no truncation marker of any kind.
    assert_eq!(
        local,
        format!("\"{}\"", "A".repeat(500)),
        "expected full 500-char string, got {local}"
    );
    assert!(
        !local.contains("..."),
        "expected no truncation marker in verbose output: {local}"
    );
}

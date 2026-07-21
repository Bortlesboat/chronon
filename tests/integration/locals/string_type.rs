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

// A fast-local whose *name* is longer than the normal 96-char cap. Normal mode
// clips the name (with a marker); verbose shows the whole name. Guards that the
// name policy reaches fast-local names, not just mapping keys.
const LONG_NAME_LEN: usize = 150;

fn long_local_name() -> String {
    format!("v_{}", "n".repeat(LONG_NAME_LEN - 2))
}

fn long_name_script() -> String {
    let name = long_local_name();
    format!(
        r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {{port}}))

def first_func():
    {name} = 1
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#
    )
}

#[test]
fn test_verbose_shows_full_long_local_name_process() {
    let threads = run_script_and_get_frame_data_with_mode_and_frames(
        &long_name_script(),
        true,
        chronon::LocalRenderMode::Verbose,
        &["first_func"],
    );
    let name = long_local_name();
    let first = frame_data(&threads, &["first_func"], "first_func");
    let binding = first
        .bindings
        .iter()
        .find(|b| b.name.value == name)
        .unwrap_or_else(|| {
            panic!(
                "long-named local missing; names: {:?}",
                first
                    .bindings
                    .iter()
                    .map(|b| &b.name.value)
                    .collect::<Vec<_>>()
            )
        });
    // Verbose keeps the whole 150-char name with no dropped codepoints.
    assert_eq!(binding.name.value.chars().count(), LONG_NAME_LEN);
    assert_eq!(binding.name.omitted, chronon::preview::Omitted::None);
}

#[test]
fn test_normal_clips_long_local_name_with_marker_process() {
    let threads =
        run_script_and_get_frame_data_with_frames(&long_name_script(), true, &["first_func"]);
    let name = long_local_name();
    let first = frame_data(&threads, &["first_func"], "first_func");
    // Normal mode clips the name to 96 chars but records the dropped codepoints
    // as an omission, so the CLI can render a marker instead of silently cutting.
    let binding = first
        .bindings
        .iter()
        .find(|b| {
            name.starts_with(b.name.value.as_str())
                && b.name.omitted != chronon::preview::Omitted::None
        })
        .expect("expected a clipped long-named local with an omission");
    assert_eq!(binding.name.value.chars().count(), 96);
    assert_eq!(
        binding.name.omitted,
        chronon::preview::Omitted::Count(LONG_NAME_LEN - 96)
    );
}

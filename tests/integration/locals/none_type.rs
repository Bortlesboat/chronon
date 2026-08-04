use super::support::*;

#[test]
fn test_none_local_and_argument_process() {
    let threads = run_script_and_get_locals(&simple_roundtrip_script("None"), true);
    assert_simple_roundtrip_locals("None", threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_none_local_and_argument_core() {
    let Some(threads) = run_script_and_get_locals_for_core(&simple_roundtrip_script("None"), true)
    else {
        eprintln!("Skipping none core test: gcore unavailable");
        return;
    };
    assert_simple_roundtrip_locals("None", threads);
}

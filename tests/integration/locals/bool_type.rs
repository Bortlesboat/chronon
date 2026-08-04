use super::support::*;

#[test]
fn test_bool_locals_true_and_false_process() {
    for lit in ["True", "False"] {
        assert_simple_roundtrip_locals(
            lit,
            run_script_and_get_locals(&simple_roundtrip_script(lit), true),
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn test_bool_locals_true_and_false_core() {
    for lit in ["True", "False"] {
        let Some(threads) = run_script_and_get_locals_for_core(&simple_roundtrip_script(lit), true)
        else {
            eprintln!("Skipping bool core test: gcore unavailable");
            return;
        };
        assert_simple_roundtrip_locals(lit, threads);
    }
}

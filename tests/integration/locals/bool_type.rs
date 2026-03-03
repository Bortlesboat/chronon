use super::support::*;

fn assert_bool_locals(lit: &str, threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");

    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");
    assert_eq!(local, lit);
    assert_eq!(arg, lit);
}

#[test]
fn test_bool_locals_true_and_false_process() {
    for lit in ["True", "False"] {
        assert_bool_locals(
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
        assert_bool_locals(lit, threads);
    }
}

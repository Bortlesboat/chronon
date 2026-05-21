use super::support::*;

// Literals that exercise 1-, 2-, and 3-digit PyLong storage. The 3-digit case
// (2**60) is load-bearing: tp_basicsize only covers the first inline digit,
// so anything past that must come from a second remote read.
const INT_LITS: [&str; 3] = ["1234", "1234567890123456", "1152921504606846976"];

#[test]
fn test_int_locals_small_and_large_process() {
    for lit in INT_LITS {
        assert_int_locals(
            lit,
            run_script_and_get_locals(&simple_roundtrip_script(lit), true),
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn test_int_locals_small_and_large_core() {
    for lit in INT_LITS {
        let Some(threads) = run_script_and_get_locals_for_core(&simple_roundtrip_script(lit), true)
        else {
            eprintln!("Skipping int core test: gcore unavailable");
            return;
        };
        assert_int_locals(lit, threads);
    }
}

fn assert_int_locals(lit: &str, threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");

    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");
    assert_eq!(local, lit);
    assert_eq!(arg, lit);
}

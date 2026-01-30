fn main() {
    // Pass CHRONON_DEFAULT_DEBUG_DIRS to the compiler if set
    println!("cargo::rerun-if-env-changed=CHRONON_DEFAULT_DEBUG_DIRS");
}

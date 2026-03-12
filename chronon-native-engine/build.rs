fn main() {
    // Pass CHRONON_DEFAULT_DEBUG_DIRS to the compiler if set.
    // If not explicitly provided, default to /usr/lib/debug.
    println!("cargo::rerun-if-env-changed=CHRONON_DEFAULT_DEBUG_DIRS");

    if std::env::var("CHRONON_DEFAULT_DEBUG_DIRS").is_err() {
        println!("cargo::rustc-env=CHRONON_DEFAULT_DEBUG_DIRS=/usr/lib/debug");
    }
}

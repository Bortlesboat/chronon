//! Build-time defaults for Linux debug-file search paths.

fn main() {
    println!("cargo::rerun-if-env-changed=CHRONON_DEFAULT_DEBUG_DIRS");

    if std::env::var_os("CHRONON_DEFAULT_DEBUG_DIRS").is_none() {
        println!("cargo::rustc-env=CHRONON_DEFAULT_DEBUG_DIRS=/usr/lib/debug");
    }
}

fn main() {
    println!("cargo::rerun-if-env-changed=CHRONON_DEFAULT_GSYM_CACHE_DIR");

    if std::env::var_os("CHRONON_DEFAULT_GSYM_CACHE_DIR").is_none() {
        println!("cargo::rustc-env=CHRONON_DEFAULT_GSYM_CACHE_DIR=/usr/lib/debug");
    }
}

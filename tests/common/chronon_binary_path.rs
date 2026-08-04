use std::path::PathBuf;

/// Get the path to the chronon binary built by cargo.
#[must_use]
pub(crate) fn chronon_binary_path() -> PathBuf {
    if let Ok(path) = std::env::var("CARGO_BIN_EXE_chronon") {
        return PathBuf::from(path);
    }

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
    let base = PathBuf::from(&manifest_dir);

    // Check various target directories (llvm-cov uses a different target dir)
    let candidates = [
        base.join("target/debug/chronon"),
        base.join("target/release/chronon"),
        base.join("target/llvm-cov-target/debug/chronon"),
        base.join("target/llvm-cov-target/release/chronon"),
    ];

    for path in &candidates {
        if path.exists() {
            return path.clone();
        }
    }

    panic!(
        "Cannot find chronon binary. Set CARGO_BIN_EXE_chronon or build first with `cargo build`.\n\
         Searched: {candidates:?}",
    );
}

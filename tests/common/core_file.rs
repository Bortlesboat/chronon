use std::process::Command;

pub(crate) fn generate_core_file(pid: i32) -> Option<(tempfile::TempDir, std::path::PathBuf)> {
    let core_dir = tempfile::TempDir::new().expect("Failed to create temp dir for core");
    let core_prefix = core_dir.path().join("core");
    let core_path = core_dir.path().join(format!("core.{pid}"));

    let output = Command::new("gcore")
        .args(["-o", core_prefix.to_str().unwrap(), &pid.to_string()])
        .output();

    match output {
        Ok(output) if output.status.success() => Some((core_dir, core_path)),
        Ok(output) => {
            eprintln!("gcore failed: {}", String::from_utf8_lossy(&output.stderr));
            None
        }
        Err(e) => {
            eprintln!("gcore not available: {e}");
            None
        }
    }
}

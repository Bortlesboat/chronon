use super::CliDiagnostic;

#[test]
fn output_probe_does_not_create_missing_final_path() {
    let temp = tempfile::TempDir::new().unwrap();
    let output = temp.path().join("profile.svg");

    super::probe_output_path_writable(output.to_str().unwrap()).unwrap();

    assert!(!output.exists());
}

#[test]
fn output_probe_rejects_non_regular_path() {
    let temp = tempfile::TempDir::new().unwrap();
    let output = temp.path().join("output-dir");
    std::fs::create_dir(&output).unwrap();

    let err = super::probe_output_path_writable(output.to_str().unwrap()).unwrap_err();

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[cfg(unix)]
#[test]
fn output_probe_rejects_fifo_path() {
    use nix::sys::stat::Mode;
    use nix::unistd::mkfifo;

    let temp = tempfile::TempDir::new().unwrap();
    let output = temp.path().join("profile.fifo");
    mkfifo(&output, Mode::from_bits_truncate(0o600)).unwrap();

    let err = super::probe_output_path_writable(output.to_str().unwrap()).unwrap_err();

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn skips_empty_sections() {
    let rendered = CliDiagnostic::warning("Switching to native-only profiling.")
        .detail("  ")
        .cause("")
        .note("\n")
        .render();

    assert!(rendered.contains("Switching to native-only profiling."));
}

#[test]
fn permission_diagnostic_adds_guidance() {
    let err =
        chronon_process::Error::permission_denied("ptrace seize failed: Operation not permitted");
    let rendered =
        super::target_error_diagnostic("Chronon couldn't attach to process 1234.", &err).render();

    assert!(rendered.contains("Chronon couldn't attach to process 1234."));
    assert!(rendered
        .contains("The operating system denied Chronon's request to inspect the target process"));
    assert!(rendered.contains("ptrace seize failed: Operation not permitted"));
    assert!(!rendered.contains("Underlying error:"));
}

#[test]
fn non_permission_diagnostic_has_no_guidance() {
    let err = chronon_process::Error::ProcessNotFound { pid: 1234 };
    let rendered =
        super::target_error_diagnostic("Chronon couldn't attach to process 1234.", &err).render();

    assert!(rendered.contains("Chronon couldn't attach to process 1234."));
    assert!(rendered.contains("process 1234 not found"));
    assert!(!rendered.contains("sudo"));
}

#[test]
fn permission_error_diagnostic_uses_underlying_os_reason() {
    let err = chronon_process::Error::memory_read(
        0x1234,
        16,
        std::io::Error::from_raw_os_error(libc::EPERM),
    );
    let rendered =
        super::target_error_diagnostic("Chronon couldn't attach to process 1234.", &err).render();

    assert!(rendered.contains("Chronon couldn't attach to process 1234."));
    assert!(rendered.contains("The kernel rejected Chronon's attempt to read the target process"));
    assert!(rendered.contains("os error 1"));
    assert!(!rendered.contains("Underlying error: failed to read 16 bytes at address 0x1234."));
}

#[test]
fn formats_old_python_runtime_message() {
    use chronon_python_engine::runtime::DetectedPythonVersion;
    let message = super::unsupported_python_runtime_message(&DetectedPythonVersion {
        major: 3,
        minor: 11,
        patch: Some(9),
        release_flags: None,
        build_suffix: None,
    });

    assert!(message.summary.contains("CPython 3.11.9"));
    assert!(message.cause.contains("CPython 3.11.9"));
    assert!(message.cause.contains("3.13+"));
}

#[test]
fn permission_error_diagnostic_shows_context_chain_without_memory_read_wrapper() {
    let err = chronon_process::Error::memory_read(
        0x1234,
        16,
        std::io::Error::from_raw_os_error(libc::EPERM),
    )
    .with_context("  while reading the Python debug-offset header from PyRuntime at 0x1234...  ")
    .with_context("...")
    .with_context(" \n ");
    let err = chronon_python_engine::Error::from(err)
        .with_context("while discovering Python runtime layout information");
    let err = chronon::Error::from(err).with_context("  while attaching .  ");

    assert_eq!(
        super::walk_permission_chain(&err).contexts,
        [
            "while attaching ",
            "while discovering Python runtime layout information",
            "while reading the Python debug-offset header from PyRuntime at 0x1234",
        ]
    );
    let rendered =
        super::target_error_diagnostic("Chronon couldn't attach to process 1234.", &err).render();

    assert!(
        rendered.contains("Operation stage: while discovering Python runtime layout information.")
    );
    assert!(
        rendered.contains("Immediate failure point: while reading the Python debug-offset header")
    );
    assert!(rendered.contains("PyRuntime"));
    assert!(rendered.contains("0x1234"));
    assert!(!rendered.contains("failed to read 16 bytes at address 0x1234"));
}

#[test]
fn output_write_diagnostic_mentions_writable_path_for_permission_denied() {
    let err = std::io::Error::from_raw_os_error(libc::EACCES);
    let rendered = super::output_write_error_diagnostic("profile.svg", &err).render();

    assert!(rendered.contains("couldn't write `profile.svg`"));
    assert!(rendered.contains("denied access while creating or updating `profile.svg`"));
    assert!(rendered.contains("writable directory"));
}

#[test]
fn output_write_diagnostic_mentions_missing_parent_directory() {
    let err = std::io::Error::from_raw_os_error(libc::ENOENT);
    let rendered = super::output_write_error_diagnostic("tmp/out/profile.svg", &err).render();

    assert!(rendered.contains("couldn't write `tmp/out/profile.svg`"));
    assert!(rendered.contains("parent directory"));
    assert!(rendered.contains("Create the destination directory first"));
}

#[test]
fn pyroscope_upload_diagnostic_explains_status_classes() {
    let err =
        std::io::Error::other("Pyroscope upload failed with HTTP 401 Unauthorized: invalid token");
    let rendered = super::pyroscope_upload_error_diagnostic(&err).render();

    assert!(rendered.contains("couldn't upload any profile windows"));
    assert!(rendered.contains("401 Unauthorized"));
    assert!(rendered.contains("authentication or tenant mismatch"));
    assert!(rendered.contains("--pyroscope-base-url"));
}

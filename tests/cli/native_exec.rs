use crate::common;
use common::ChildWaitTimeout;
use serde_json::Value;
use std::io::{BufReader, Write};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

fn visit_sample_frames(profile: &Value, mut visit: impl FnMut(f64, &str)) {
    let strings = profile["shared"]["stringArray"].as_array().unwrap();
    for thread in profile["threads"].as_array().unwrap() {
        let mut elapsed = 0.0;
        for (stack, delta) in thread["samples"]["stack"]
            .as_array()
            .unwrap()
            .iter()
            .zip(thread["samples"]["timeDeltas"].as_array().unwrap())
        {
            elapsed += delta.as_f64().unwrap();
            let mut stack = stack.as_u64();
            while let Some(index) = stack {
                let frame = thread["stackTable"]["frame"][index as usize]
                    .as_u64()
                    .unwrap() as usize;
                let function = thread["frameTable"]["func"][frame].as_u64().unwrap() as usize;
                let name = thread["funcTable"]["name"][function].as_u64().unwrap() as usize;
                visit(elapsed, strings[name].as_str().unwrap());
                stack = thread["stackTable"]["prefix"][index as usize].as_u64();
            }
        }
    }
}

fn wait_for_before_exec_sample(control: &Path, timeout: Duration) {
    let started = Instant::now();
    let stream = common::connect_unix_with_retry(control, timeout, "exec fixture readiness");
    stream
        .set_read_timeout(Some(common::CONTROL_POLL_INTERVAL))
        .unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        reader.get_mut().write_all(b"snapshot\n").unwrap();
        let mut reply = String::new();
        common::read_line_with_timeout(
            &mut reader,
            &mut reply,
            timeout.saturating_sub(started.elapsed()),
            "exec fixture snapshot",
        );
        if let Some(path) = reply.strip_prefix("ok snapshot ") {
            let profile = common::read_json_file(path.trim());
            let mut captured = false;
            visit_sample_frames(&profile, |_, name| captured |= name == "before_exec");
            if captured {
                return;
            }
        } else {
            assert_eq!(reply.trim(), "err snapshot no samples collected yet");
        }
        assert!(
            started.elapsed() < timeout,
            "no before_exec sample: {reply}"
        );
        std::thread::sleep(common::CONTROL_POLL_INTERVAL);
    }
}

fn check_exec(reader: &str) {
    let dir = common::native_fixture_build_dir();
    let source =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/native_exec.c");
    let before = dir.path().join("before-exec");
    let after = dir.path().join("after-exec");
    for (path, replacement) in [(&before, false), (&after, true)] {
        let mut command = Command::new("cc");
        command.args([
            "-O2",
            "-g",
            "-fno-omit-frame-pointer",
            "-no-pie",
            "-Wl,--section-start=.hot=0x700000",
        ]);
        if replacement {
            command.arg("-DAFTER_EXEC");
        }
        let result = command.arg(&source).arg("-o").arg(path).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let output_path = dir.path().join("profile.json");
    let control = dir.path().join("control.sock");
    let trigger = dir.path().join("exec-trigger");
    let diagnostics = NamedTempFile::new().unwrap();
    let timeout = Duration::from_secs(30);
    let mut child = scopeguard::guard(
        Command::new(common::chronon_binary_path())
            .args([
                "run",
                "--native-only",
                "--mode",
                "wall",
                "-r",
                "1000",
                "-f",
                "gecko",
                "-o",
            ])
            .arg(&output_path)
            .arg("--control")
            .arg(format!("unix:{}", control.display()))
            .arg("--")
            .arg(&before)
            .arg(&after)
            .arg(&trigger)
            .env("CHRONON_MEMORY_READER", reader)
            .env("RUST_LOG", "warn")
            .stdout(diagnostics.as_file().try_clone().unwrap())
            .stderr(diagnostics.as_file().try_clone().unwrap())
            .spawn()
            .unwrap(),
        |mut child| {
            let _ = child.kill();
            let _ = child.wait();
        },
    );
    wait_for_before_exec_sample(&control, timeout);
    std::fs::write(&trigger, b"exec\n").unwrap();
    let status = child.wait_timeout(timeout).unwrap();
    let diagnostics = std::fs::read_to_string(diagnostics.path()).unwrap();
    let status = status.unwrap_or_else(|| panic!("recorder timed out: {diagnostics}"));
    assert!(status.success(), "{diagnostics}");
    assert!(
        !diagnostics.contains("failed to capture native thread state"),
        "{diagnostics}"
    );
    let after_ns: u64 = diagnostics
        .lines()
        .find_map(|line| line.strip_prefix("AFTER_EXEC_REALTIME_NS "))
        .expect("replacement image did not start")
        .parse()
        .unwrap();
    let profile = common::read_json_file(output_path.to_str().unwrap());
    let after_ms = after_ns as f64 / 1_000_000.0 - profile["meta"]["startTime"].as_f64().unwrap();
    let mut old_samples = 0;
    let mut new_samples = 0;
    visit_sample_frames(&profile, |elapsed, name| match name {
        "before_exec" => {
            old_samples += 1;
            assert!(
                elapsed <= after_ms,
                "old image name at {elapsed} ms after exec at {after_ms} ms ({reader})"
            );
        }
        "after_exec" => new_samples += 1,
        _ => {}
    });
    assert!(old_samples > 0, "no capture from the original image");
    assert!(new_samples > 0, "no capture from the replacement image");
}

#[test]
fn proc_mem_captures_after_exec() {
    check_exec("proc-mem");
}

#[test]
fn process_vm_readv_uses_new_symbols_after_exec() {
    check_exec("process-vm-readv");
}

use super::*;

const LARGE_NATIVE_FRAME: &str = r#"
#include <stdio.h>

__attribute__((noinline)) void large_native_frame(void) {
    volatile unsigned char stack[8192] = {0};
    puts("ready");
    fflush(stdout);
    for (;;) {
        stack[0]++;
        __asm__ volatile("" : : "r"(stack) : "memory");
    }
}

__attribute__((noinline)) void native_frame_caller(void) {
    large_native_frame();
}

int main(void) {
    native_frame_caller();
}
"#;

#[test]
fn native_only_marks_partial_stacks_in_live_dumps() {
    let fixture = NativeFixture::spawn_c(LARGE_NATIVE_FRAME);
    for (size, max_frames, truncated) in
        [(1024, 1024, true), (131072, 1024, false), (131072, 1, true)]
    {
        let output = run_chronon(&[
            "dump",
            "--native-only",
            "--blocking",
            "--no-source",
            "--pid",
            &fixture.pid().to_string(),
            "--native-stack-size",
            &size.to_string(),
            "--native-max-frames",
            &max_frames.to_string(),
        ]);
        let text = common::combined_output(&output);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("large_native_frame"), "{text}");
        // A small stack copy can still contain the saved return address.
        if !truncated || max_frames == 1 {
            assert_eq!(text.contains("native_frame_caller"), !truncated, "{text}");
        }
        assert_eq!(text.contains("<stack truncated>"), truncated, "{text}");
    }
}

#[test]
fn native_only_reports_truncation_in_deferred_profiles_and_stats() {
    let fixture = NativeFixture::spawn_c(LARGE_NATIVE_FRAME);
    let directory = TempDir::new().unwrap();
    for (size, max_frames, expected_error) in [
        (1024, 1024, Some("Stack copy too small (truncated unwind)")),
        (131072, 1024, None),
        (131072, 1, Some("Frame limit reached (truncated unwind)")),
    ] {
        let truncated = expected_error.is_some();
        let profile = NamedTempFile::new_in(directory.path()).unwrap();
        let args = [
            "run",
            "--native-only",
            "--pid",
            &fixture.pid().to_string(),
            "--native-stack-size",
            &size.to_string(),
            "--native-max-frames",
            &max_frames.to_string(),
            "--rate",
            "100",
            "-f",
            "stackcollapse",
            "-o",
            profile.path().to_str().unwrap(),
            "--show-stats",
            "--stats-format",
            "json",
        ];
        let (status, text) = record_until(&args, |control| {
            wait_for_profile_sample(control.unwrap(), &["large_native_frame"]);
        });
        assert!(status.success(), "{text}");
        let stacks = std::fs::read_to_string(profile.path()).unwrap();
        let mut observed = 0;
        for line in stacks
            .lines()
            .filter(|line| line.contains("large_native_frame"))
        {
            observed += 1;
            if !truncated || max_frames == 1 {
                assert_eq!(line.contains("native_frame_caller"), !truncated, "{line}");
            }
            assert_eq!(line.contains("<stack truncated>"), truncated, "{line}");
            if truncated {
                assert!(line.starts_with("<stack truncated>"), "{line}");
                assert_eq!(line.matches("<stack truncated>").count(), 1, "{line}");
            }
        }
        assert!(observed > 0, "{stacks}");
        let start = text.find('{').expect("missing JSON stats");
        let mut values =
            serde_json::Deserializer::from_str(&text[start..]).into_iter::<serde_json::Value>();
        let stats = values.next().unwrap().unwrap();
        let errors = stats
            .pointer("/failed_sample_stats/overview/total_errors")
            .and_then(serde_json::Value::as_u64)
            .expect("missing sample error count");
        assert_eq!(errors > 0, truncated, "{stats}");
        if let Some(expected_error) = expected_error {
            assert!(
                stats["failed_sample_stats"]["errors"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|error| {
                        error["kind"] == expected_error && error["count"].as_u64().unwrap() > 0
                    }),
                "{stats}"
            );
        }
    }
}

#[test]
fn native_only_binary_replay_keeps_truncation_without_stats() {
    let fixture = NativeFixture::spawn_c(LARGE_NATIVE_FRAME);
    let directory = TempDir::new().unwrap();
    let binary = NamedTempFile::new_in(directory.path()).unwrap();
    let args = [
        "run",
        "--native-only",
        "--pid",
        &fixture.pid().to_string(),
        "--native-stack-size",
        "1024",
        "--rate",
        "100",
        "-f",
        "binary",
        "-o",
        binary.path().to_str().unwrap(),
    ];
    let (status, text) = record_until(&args, |control| {
        wait_for_profile_sample(control.unwrap(), &["large_native_frame"]);
    });
    assert!(status.success(), "{text}");
    drop(fixture);
    let profile = NamedTempFile::new().unwrap();
    let output = run_chronon(&[
        "replay",
        binary.path().to_str().unwrap(),
        "-f",
        "stackcollapse",
        "-o",
        profile.path().to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        common::combined_output(&output)
    );
    let stacks = std::fs::read_to_string(profile.path()).unwrap();
    let relevant: Vec<_> = stacks
        .lines()
        .filter(|line| line.contains("large_native_frame"))
        .collect();
    assert!(!relevant.is_empty(), "{stacks}");
    for line in relevant {
        assert!(line.starts_with("<stack truncated>"), "{line}");
        assert_eq!(line.matches("<stack truncated>").count(), 1, "{line}");
    }
}

#[test]
fn native_only_core_dump_marks_the_frame_limit() {
    let fixture = NativeFixture::spawn_c(LARGE_NATIVE_FRAME);
    let Some((_directory, core_path)) = generate_core_file(fixture.pid()) else {
        eprintln!("Skipping native core truncation check: gcore not available");
        return;
    };
    for (max_frames, truncated) in [(1, true), (1024, false)] {
        let output = run_chronon(&[
            "dump",
            "--core",
            core_path.to_str().unwrap(),
            "--native-only",
            "--no-source",
            "--native-max-frames",
            &max_frames.to_string(),
        ]);
        let text = common::combined_output(&output);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("large_native_frame"), "{text}");
        assert_eq!(text.contains("native_frame_caller"), !truncated, "{text}");
        assert_eq!(text.contains("<stack truncated>"), truncated, "{text}");
    }
}

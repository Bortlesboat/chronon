#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    any(target_env = "gnu", target_env = "musl")
))]

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use chronon_process::{otel_context::ThreadContextReader, LinuxProcess, TraceContext};

#[test]
fn reads_only_the_span_published_by_each_thread() {
    let dir = tempfile::tempdir().unwrap();
    let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let cc = if cfg!(target_env = "musl") {
        "musl-gcc"
    } else {
        "cc"
    };
    for (source, output, flags) in [
        ("otel_tls.c", "otel_tls.so", &["-shared", "-fPIC"][..]),
        ("otel_publisher.c", "publisher", &["-pthread", "-ldl"][..]),
    ] {
        let status = Command::new(cc)
            .current_dir(dir.path())
            .arg(sources.join(source))
            .args(flags)
            .args(["-o", output])
            .status()
            .expect("compile the target with its libc");
        assert!(status.success(), "{cc} failed to compile {source}");
    }

    let mut child = Command::new(dir.path().join("publisher"))
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut handles = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut handles)
        .unwrap();
    let process = LinuxProcess::new(child.id() as i32).unwrap();
    let mut reader = ThreadContextReader::default();
    reader.refresh(&process);
    let spans: Vec<_> = handles
        .split_whitespace()
        .map(|handle| reader.read_pthread(&process, handle.parse().unwrap()))
        .collect();
    // wait closes stdin, which releases both publisher threads.
    assert!(child.wait().unwrap().success());
    assert_eq!(
        spans,
        [
            Some(TraceContext {
                trace_id: *b"trace-0000000001",
                span_id: *b"span-001"
            }),
            Some(TraceContext {
                trace_id: *b"trace-0000000002",
                span_id: *b"span-002"
            }),
            None,
        ]
    );
}

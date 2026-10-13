use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use chronon::{InitializedPythonUnwinder, InterpreterResult, PythonUnwinder, UnwinderConfig};
use chronon_formats::collectors::binary_format::ProfileReader;
use chronon_formats::collectors::{BinaryCollector, Collector};

use super::support::*;

#[test]
fn cache_hit_same_stack_reaches_binary_collector() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def level3():
    sock.sendall(b"sync1")
    sock.recv(16)
    sock.sendall(b"sync2")
    sock.recv(16)
    sock.sendall(b"sync3")
    sock.recv(16)

def level2():
    level3()

def level1():
    level2()

level1()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };
    let expected = &["level1", "level2", "level3"];

    // WHEN
    // Prime the frame cache twice, then record its counters before the third
    // sample takes the cached path under test.
    let frames1 = sample_frames(&mut stream, &mut unwinder, b"sync1", b"ack", expected);
    let frames2 = sample_frames(&mut stream, &mut unwinder, b"sync2", b"ack", expected);
    let (hits_before, frames_from_cache_before) = unwinder
        .frame_cache_stats()
        .map(|stats| (stats.hits, stats.frames_from_cache))
        .expect("frame cache must be enabled");
    let frame_list3 = sample_frame_list(&mut stream, &mut unwinder, b"sync3", b"done", expected)
        .expect("frames3 should be present");

    // THEN
    let frames1 = frames1.expect("frames1 should be present");
    let frames2 = frames2.expect("frames2 should be present");
    let frames3: Vec<_> = (&frame_list3).into_iter().collect();
    assert_eq!(frames1.len(), frames2.len(), "Frame count should match");
    assert_eq!(frames2.len(), frames3.len(), "Frame count should match");
    assert_eq!(
        frames1[0].func_name.as_ref(),
        "level3",
        "Current frame should be 'level3'"
    );
    assert_eq!(frames1[0].func_name, frames2[0].func_name);
    assert_eq!(frames2[0].func_name, frames3[0].func_name);
    let cache_stats = unwinder
        .frame_cache_stats()
        .expect("frame cache must be enabled");
    assert!(
        cache_stats.hits > hits_before,
        "third sample must hit the frame cache"
    );
    assert!(
        cache_stats.frames_from_cache - frames_from_cache_before
            >= u64::try_from(expected.len() - 1).unwrap(),
        "third sample must reuse the cached tail"
    );

    // Pass the cached frame list through a collector to check that its owned
    // frame data remains valid outside the unwinder call.
    let output_dir = tempfile::tempdir().expect("create collector output directory");
    let output_path = output_dir.path().join("cached.chronon");
    let output = output_path.to_str().expect("UTF-8 collector output path");
    let mut collector = BinaryCollector::new(
        output,
        (3, 15, 0),
        1_000_000,
        std::num::NonZeroU64::new(1_000),
        false,
    )
    .expect("create binary collector");
    collector
        .collect(
            fixture.pid(),
            1,
            1_001_000,
            &frame_list3,
            chronon::ThreadStatus::empty(),
        )
        .expect("collect cached frame list");
    Box::new(collector)
        .finish()
        .expect("finish binary collector");

    let reader = ProfileReader::open(output).expect("open cached frame profile");
    let mut samples = reader.samples().expect("open cached frame samples");
    let sample = samples
        .next_sample()
        .expect("cached sample")
        .expect("read cached sample");
    let names: Vec<_> = sample
        .frames
        .iter()
        .map(|&index| {
            reader
                .resolve(index)
                .expect("resolve cached frame")
                .func_name
        })
        .collect();
    assert!(expected
        .iter()
        .all(|expected| names.iter().any(|name| name == expected)));
}

#[test]
fn test_line_number_updates() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def outer():
    inner()

def inner():
    sock.sendall(b"line_a")
    sock.recv(16)  # line 14
    sock.sendall(b"line_b")
    sock.recv(16)  # line 16
    sock.sendall(b"line_c")
    sock.recv(16)  # line 18
    sock.sendall(b"line_d")
    sock.recv(16)  # line 20

outer()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let config = cached_unwinder_config();
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");
    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");
    let expected = &["inner"];

    // WHEN
    let frames_a = sample_frames(&mut stream, &mut unwinder, b"line_a", b"ack", expected);
    let frames_b = sample_frames(&mut stream, &mut unwinder, b"line_b", b"ack", expected);
    let frames_c = sample_frames(&mut stream, &mut unwinder, b"line_c", b"ack", expected);
    let frames_d = sample_frames(&mut stream, &mut unwinder, b"line_d", b"done", expected);

    // THEN
    let frames_a = frames_a.expect("frames_a");
    let frames_b = frames_b.expect("frames_b");
    let frames_c = frames_c.expect("frames_c");
    let frames_d = frames_d.expect("frames_d");
    let inner_a = &frames_a[0];
    let inner_b = &frames_b[0];
    let inner_c = &frames_c[0];
    let inner_d = &frames_d[0];
    let inner_frames = [inner_a, inner_b, inner_c, inner_d];
    for (i, frame) in inner_frames.iter().enumerate() {
        assert!(
            frame.func_name.as_ref() == "inner",
            "Frame {} should be 'inner', got '{}'",
            i,
            frame.func_name
        );
    }
    let line_numbers: Vec<_> = inner_frames.iter().map(|f| f.location.lineno).collect();
    for (i, &line) in line_numbers.iter().enumerate() {
        assert!(line > 0, "Line {i} should be > 0, got {line}");
    }
    let is_strictly_increasing = line_numbers.windows(2).all(|w| w[0] < w[1]);
    assert!(
        is_strictly_increasing,
        "Line numbers should be strictly increasing: {line_numbers:?}"
    );
}

#[test]
fn test_cache_invalidation_on_return() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def inner():
    sock.sendall(b"at_inner")
    sock.recv(16)

def outer():
    inner()
    sock.sendall(b"at_outer")
    sock.recv(16)

outer()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };

    // WHEN
    let frames_deep = sample_frames(
        &mut stream,
        &mut unwinder,
        b"at_inner",
        b"ack",
        &["inner", "outer"],
    );
    let frames_shallow =
        sample_frames(&mut stream, &mut unwinder, b"at_outer", b"done", &["outer"]);

    // THEN
    let frames_deep = frames_deep.expect("frames_deep");
    let frames_shallow = frames_shallow.expect("frames_shallow");
    let funcs_deep = func_names(&frames_deep);
    let funcs_shallow = func_names(&frames_shallow);
    assert_has_funcs!(funcs_deep, "inner", "outer");
    assert_no_funcs!(funcs_shallow, "inner");
    assert_has_funcs!(funcs_shallow, "outer");
}

#[test]
fn test_cache_invalidation_on_call() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def deeper():
    sock.sendall(b"at_deeper")
    sock.recv(16)

def middle():
    sock.sendall(b"at_middle")
    sock.recv(16)
    deeper()

def top():
    middle()

top()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };

    // WHEN
    let frames_before = sample_frames(
        &mut stream,
        &mut unwinder,
        b"at_middle",
        b"ack",
        &["middle", "top"],
    );
    let frames_after = sample_frames(
        &mut stream,
        &mut unwinder,
        b"at_deeper",
        b"done",
        &["deeper", "middle", "top"],
    );

    // THEN
    let frames_before = frames_before.expect("frames_before");
    let frames_after = frames_after.expect("frames_after");
    let funcs_before = func_names(&frames_before);
    let funcs_after = func_names(&frames_after);
    assert_has_funcs!(funcs_before, "middle", "top");
    assert_no_funcs!(funcs_before, "deeper");
    assert_has_funcs!(funcs_after, "deeper", "middle", "top");
}

#[test]
fn test_partial_stack_reuse() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def func_c():
    sock.sendall(b"at_c")
    sock.recv(16)

def func_d():
    sock.sendall(b"at_d")
    sock.recv(16)

def func_b():
    func_c()
    func_d()

def func_a():
    func_b()

func_a()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };

    // WHEN
    let frames_c = sample_frames(
        &mut stream,
        &mut unwinder,
        b"at_c",
        b"ack",
        &["func_a", "func_b", "func_c"],
    );

    // WHEN
    let frames_d = sample_frames(
        &mut stream,
        &mut unwinder,
        b"at_d",
        b"done",
        &["func_a", "func_b", "func_d"],
    );

    // THEN
    let frames_c = frames_c.expect("frames_c");
    let frames_d = frames_d.expect("frames_d");
    let funcs_c = func_names(&frames_c);
    let funcs_d = func_names(&frames_d);
    assert_has_funcs!(funcs_c, "func_a", "func_b", "func_c");
    assert_no_funcs!(funcs_c, "func_d");
    assert_has_funcs!(funcs_d, "func_a", "func_b", "func_d");
    assert_no_funcs!(funcs_d, "func_c");
}

#[test]
fn test_recursive_frames() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = recursion_script(port, 5);
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };

    // WHEN
    let frames1 = sample_frames(&mut stream, &mut unwinder, b"ready1", b"ack", &["recurse"]);
    let (hits_before, frames_from_cache_before) = unwinder
        .frame_cache_stats()
        .map(|stats| (stats.hits, stats.frames_from_cache))
        .expect("frame cache must be enabled");
    let frames2 = sample_frames(&mut stream, &mut unwinder, b"ready2", b"done", &["recurse"]);

    // THEN
    let frames1 = frames1.expect("frames1");
    let frames2 = frames2.expect("frames2");
    let recurse_count = frames1
        .iter()
        .filter(|frame| frame.is_func("recurse"))
        .count();
    assert_eq!(recurse_count, 6, "Should have 6 recursive frames");
    let recurse_count2 = frames2
        .iter()
        .filter(|frame| frame.is_func("recurse"))
        .count();
    assert_eq!(
        recurse_count, recurse_count2,
        "Both samples should have same frame count"
    );
    assert_eq!(
        frames1.len(),
        frames2.len(),
        "Frame list lengths should match"
    );
    assert_eq!(
        frames1[0].func_name, frames2[0].func_name,
        "Current frame func_name should match"
    );
    let cache_stats = unwinder
        .frame_cache_stats()
        .expect("frame cache must be enabled");
    assert!(cache_stats.hits > hits_before, "second sample must hit");
    assert!(
        cache_stats.frames_from_cache > frames_from_cache_before,
        "second sample must reuse recursive callers"
    );
}

#[test]
fn test_cache_vs_no_cache_equivalence() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = recursion_script(port, 50);
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let Some(mut unwinder_cached) = attach_cached(fixture.pid()) else {
        return;
    };

    // WHEN
    let frames_cached = sample_frames(
        &mut stream,
        &mut unwinder_cached,
        b"ready1",
        b"ack",
        &["recurse"],
    );
    drop(unwinder_cached);

    // WHEN
    let config_no_cache = UnwinderConfig::default();
    let unwinder_no_cache = create_unwinder_with_config_and_retry(fixture.pid(), config_no_cache)
        .expect("Failed to create non-cached unwinder");
    let mut unwinder_no_cache = unwinder_no_cache
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");
    let frames_no_cache = sample_frames(
        &mut stream,
        &mut unwinder_no_cache,
        b"ready2",
        b"done",
        &["recurse"],
    );

    // THEN
    let frames_cached = frames_cached.expect("frames_cached");
    let frames_no_cache = frames_no_cache.expect("frames_no_cache");
    assert_eq!(
        frames_cached.len(),
        frames_no_cache.len(),
        "Cached and non-cached should have same frame count"
    );
    let funcs_cached = func_names(&frames_cached);
    let funcs_no_cache = func_names(&frames_no_cache);
    assert_eq!(
        funcs_cached, funcs_no_cache,
        "Function names should match between cached and non-cached"
    );
}

/// Generate the Python script for the cache per-thread isolation test.
fn cache_isolation_script(port: u16) -> String {
    format!(
        r#"
import time, sys, socket, threading

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

lock = threading.Lock()

def sync(msg):
    with lock:
        sock.sendall(msg + b"\n")
        sock.recv(1)

# Thread 1 functions
def baz1():
    sync(b"t1:baz1")

def bar1():
    baz1()

def blech1():
    sync(b"t1:blech1")

def foo1():
    bar1()  # Goes down to baz1, syncs
    blech1()  # Returns up, goes down to blech1, syncs

# Thread 2 functions
def baz2():
    sync(b"t2:baz2")

def bar2():
    baz2()

def blech2():
    sync(b"t2:blech2")

def foo2():
    bar2()  # Goes down to baz2, syncs
    blech2()  # Returns up, goes down to blech2, syncs

t1 = threading.Thread(target=foo1)
t2 = threading.Thread(target=foo2)
t1.start()
t2.start()
t1.join()
t2.join()
"#
    )
}

/// Map a sync message to the functions expected to be on the stack at that point.
fn cache_isolation_required_funcs(msg: &str) -> Vec<&str> {
    match msg {
        "t1:baz1" => vec!["baz1", "bar1", "foo1"],
        "t2:baz2" => vec!["baz2", "bar2", "foo2"],
        "t1:blech1" => vec!["blech1", "foo1"],
        "t2:blech2" => vec!["blech2", "foo2"],
        _ => panic!("Unexpected message: {msg:?}"),
    }
}

/// Assert that functions in `funcs` include all `required` names and none of the `forbidden` names.
fn assert_funcs_match(funcs: &[String], required: &[&str], forbidden: &[&str], label: &str) {
    for r in required {
        assert!(
            funcs.iter().any(|f| f == *r),
            "{label} should have '{r}'. Got: {funcs:?}"
        );
    }
    for f in forbidden {
        assert!(
            !funcs.iter().any(|s| s == *f),
            "{label} should not have '{f}'. Got: {funcs:?}"
        );
    }
}

/// Verify cache isolation assertions for the baz and blech sync points.
fn assert_cache_isolation(results: &HashMap<String, Vec<String>>) {
    let t1_baz = results.get("t1:baz1").expect("missing t1:baz1 snapshot");
    let t2_baz = results.get("t2:baz2").expect("missing t2:baz2 snapshot");
    assert_funcs_match(
        t1_baz,
        &["baz1", "bar1", "foo1"],
        &["baz2", "bar2", "foo2"],
        "t1_baz",
    );
    assert_funcs_match(
        t2_baz,
        &["baz2", "bar2", "foo2"],
        &["baz1", "bar1", "foo1"],
        "t2_baz",
    );
    let t1_blech = results
        .get("t1:blech1")
        .expect("missing t1:blech1 snapshot");
    let t2_blech = results
        .get("t2:blech2")
        .expect("missing t2:blech2 snapshot");
    assert_funcs_match(
        t1_blech,
        &["blech1", "foo1"],
        &["bar1", "baz1", "blech2", "foo2"],
        "t1_blech",
    );
    assert_funcs_match(
        t2_blech,
        &["blech2", "foo2"],
        &["bar2", "baz2", "blech1", "foo1"],
        "t2_blech",
    );
}

#[test]
fn test_cache_per_thread_isolation() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = cache_isolation_script(port);
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    stream
        .set_read_timeout(Some(SHORT_TIMEOUT))
        .expect("Failed to set timeout");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };

    // WHEN
    let results = collect_sync_snapshots(
        &mut stream,
        &mut unwinder,
        4,
        cache_isolation_required_funcs,
    );

    // THEN
    assert_cache_isolation(&results);
}

/// Cached mode starts with no stack chunks so full hits stay cheap. A partial
/// hit must snapshot chunks before parsing the changed part of the stack.
#[test]
fn cache_miss_snapshots_stack_chunks_before_walking_chain() {
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def phase_one_leaf():
    sock.sendall(b"phase1")
    sock.recv(16)

def phase_one_mid():
    phase_one_leaf()

def phase_one_root():
    phase_one_mid()

def phase_two_leaf():
    sock.sendall(b"phase2")
    sock.recv(16)

def phase_two_mid():
    phase_two_leaf()

def phase_two_root():
    phase_two_mid()

phase_one_root()
phase_two_root()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), cached_unwinder_config())
        .expect("Failed to create unwinder");

    if lacks_frame_cache(&unwinder) {
        return;
    }

    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

    let _phase1 = sample_frames(
        &mut stream,
        &mut unwinder,
        b"phase1",
        b"ack1",
        &["phase_one_leaf", "phase_one_mid", "phase_one_root"],
    )
    .expect("phase1 sample missing");

    let phase2 = sample_frames(
        &mut stream,
        &mut unwinder,
        b"phase2",
        b"done",
        &["phase_two_leaf", "phase_two_mid", "phase_two_root"],
    )
    .expect("phase2 sample missing");

    let funcs_phase2 = func_names(&phase2);

    assert_no_funcs!(
        funcs_phase2,
        "phase_one_leaf",
        "phase_one_mid",
        "phase_one_root"
    );
    let stats = unwinder.frame_cache_stats().expect("frame cache stats");
    assert!(
        stats.partial_hits >= 1,
        "phase two should have reused the module tail: {stats:?}"
    );
}

#[test]
fn top_moved_fallback_avoids_systematic_caller_loss() {
    let script = r#"
import socket, select

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def leaf(x):
    return (x * x + 3) % 1000003

def middle(x):
    return leaf(x) + leaf(x + 1)

def top():
    sock.sendall(b"ready\n")
    x = 0
    while not select.select([sock], [], [], 0)[0]:
        for _ in range(10000):
            x = middle(x)
    sock.sendall(b"done\n")

top()
"#;
    let (fixture, mut stream) =
        spawn_ready_python_fixture(script, b"ready\n").expect("churn worker never became ready");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };
    let mut stop = stream.try_clone().expect("clone worker control socket");
    let mut buffer = Vec::new();
    let mut leaf_sightings = 0;
    let mut broken = Vec::new();

    sample_until_marker(
        &mut stream,
        &mut unwinder,
        &mut buffer,
        b"done\n",
        |trace| {
            for interp in trace {
                for thread in &interp.threads {
                    let funcs = func_names(&thread.stack);
                    let Some(leaf) = funcs.iter().position(|name| *name == "leaf") else {
                        continue;
                    };
                    leaf_sightings += 1;
                    if leaf_sightings == 100 {
                        stop.write_all(b"stop").expect("stop churn worker");
                    }
                    let middle = funcs.iter().position(|name| *name == "middle");
                    let top = funcs.iter().position(|name| *name == "top");
                    if !matches!((middle, top), (Some(middle), Some(top)) if leaf < middle && middle < top)
                    {
                        broken.push(funcs.into_iter().map(str::to_owned).collect::<Vec<_>>());
                    }
                }
            }
        },
    );

    assert!(
        leaf_sightings >= 100,
        "saw only {leaf_sightings} leaf samples"
    );
    assert!(
        broken.len() * 20 <= leaf_sightings,
        "moving-top fallback lost callers in {}/{} leaf samples: {:?}",
        broken.len(),
        leaf_sightings,
        &broken[..broken.len().min(5)]
    );
    assert!(
        unwinder
            .frame_cache_stats()
            .is_some_and(|stats| stats.cause(chronon::MissCause::TopMoved) > 0),
        "the test never exercised the moving-top fallback"
    );
}

/// After `deep_call()` returns, the next sample matches `<module>` in the
/// cached stack. The changed prefix includes the matched frame, so the cached
/// tail must start below it rather than duplicating `<module>`.
#[test]
fn partial_hit_fallback_skips_matched_frame() {
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def bottom_fn():
    sock.sendall(b"phase1")
    sock.recv(16)

def deep_call():
    bottom_fn()

def shallow_call():
    sock.sendall(b"phase2")
    sock.recv(16)

deep_call()
shallow_call()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), cached_unwinder_config())
        .expect("Failed to create unwinder");

    if lacks_frame_cache(&unwinder) {
        return;
    }

    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

    let _phase1 = sample_frames(
        &mut stream,
        &mut unwinder,
        b"phase1",
        b"ack1",
        &["bottom_fn"],
    )
    .expect("phase1 sample missing");

    let phase2 = sample_frames(
        &mut stream,
        &mut unwinder,
        b"phase2",
        b"done",
        &["shallow_call"],
    )
    .expect("phase2 sample missing");

    let stats = unwinder.frame_cache_stats().expect("frame cache stats");
    assert!(
        stats.partial_hits >= 1,
        "phase two should have reused the module tail: {stats:?}"
    );
    let dup = phase2
        .windows(2)
        .find(|w| w[0].func_name == w[1].func_name && w[0].location.lineno == w[1].location.lineno);
    assert!(
        dup.is_none(),
        "adjacent duplicate frame in phase2 sample. Stack: {:?}",
        phase2
            .iter()
            .map(|f| format!("{}@{}:{}", f.func_name, f.file_name, f.location.lineno))
            .collect::<Vec<_>>(),
    );
}

/// CPython can park the cache bookmark on an interpreter-owned entry shim
/// after Python returns into C. Nothing below that shim advances the sequence,
/// so the shim cannot prove which Python caller is live.
#[test]
fn entry_shim_bookmark_never_reuses_a_stale_caller() {
    const ITERS: usize = 8;
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def sync(msg):
    sock.sendall(msg)
    sock.recv(16)

def leaf(_):
    sync(b'in_leaf')

def caller():
    list(map(leaf, [0]))

def base_a():
    caller()

def base_b():
    caller()

for _ in range({ITERS}):
    base_a()
    base_b()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };

    let mut wrong = Vec::new();
    for iteration in 0..ITERS * 2 {
        let (expected, forbidden) = if iteration % 2 == 0 {
            ("base_a", "base_b")
        } else {
            ("base_b", "base_a")
        };
        let frames = sample_frames(&mut stream, &mut unwinder, b"in_leaf", b"go", &["leaf"])
            .expect("sample at leaf");
        let names = func_names(&frames);
        if !names.contains(&expected) || names.contains(&forbidden) {
            wrong.push((
                iteration,
                names.into_iter().map(str::to_owned).collect::<Vec<_>>(),
            ));
        }
    }

    assert!(
        wrong.is_empty(),
        "stale caller served from cache: {wrong:?}"
    );
}

fn func_names<'a>(frames: impl IntoIterator<Item = &'a chronon::FrameInfo>) -> Vec<&'a str> {
    frames
        .into_iter()
        .map(|frame| frame.func_name.as_ref())
        .collect()
}

fn cached_unwinder_config() -> UnwinderConfig {
    UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: Some(chronon::FrameCacheConfig::default()),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn attach_cached(pid: i32) -> Option<InitializedPythonUnwinder> {
    let unwinder = create_unwinder_with_config_and_retry(pid, cached_unwinder_config())
        .expect("Failed to create unwinder");
    if lacks_frame_cache(&unwinder) {
        return None;
    }
    Some(
        unwinder
            .init(chronon::ThreadSelection::AllThreads)
            .expect("Failed to init"),
    )
}

fn recursion_script(port: u16, depth: usize) -> String {
    format!(
        r#"
import socket
import sys

sys.setrecursionlimit(3000)

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def recurse(n):
    if n <= 0:
        sock.sendall(b"ready1")
        sock.recv(16)
        sock.sendall(b"ready2")
        sock.recv(16)
    else:
        recurse(n - 1)

recurse({depth})
"#
    )
}

fn growing_recursion_script(port: u16, cached_depth: usize, extra_depth: usize) -> String {
    format!(
        r#"
import socket
import sys

sys.setrecursionlimit(4000)

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def grow(n):
    if n <= 0:
        sock.sendall(b"ready2")
        sock.recv(16)
    else:
        grow(n - 1)

def recurse(n):
    if n <= 0:
        sock.sendall(b"ready1")
        sock.recv(16)
        grow({extra_depth})
    else:
        recurse(n - 1)

recurse({cached_depth})
"#
    )
}

fn lacks_frame_cache(unwinder: &PythonUnwinder) -> bool {
    if unwinder.supports_frame_cache() {
        return false;
    }
    eprintln!(
        "Skipping test: Python {} lacks frame cache support",
        unwinder.debug_offsets().version_string()
    );
    true
}

/// Pull any waiting bytes into `buffer` (1 ms poll) and report whether
/// `marker` has been seen so far. Callers keep one buffer per stream so no
/// bytes are lost between markers.
fn poll_for_marker(stream: &mut TcpStream, buffer: &mut Vec<u8>, marker: &[u8]) -> bool {
    if buffer.windows(marker.len()).any(|w| w == marker) {
        return true;
    }
    let mut chunk = [0u8; 4096];
    match stream.read(&mut chunk) {
        Ok(0) => panic!(
            "connection closed while waiting for {:?}",
            String::from_utf8_lossy(marker)
        ),
        Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        Err(ref e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) => {}
        Err(e) => panic!("poll read error: {e}"),
    }
    buffer.windows(marker.len()).any(|w| w == marker)
}

/// Sample as fast as possible until `marker` arrives, feeding every
/// successful sweep to `check`. Concurrent target activity can legitimately
/// fail individual sweeps (threads and frames die mid-walk), so correctness
/// is asserted on the successful ones. Returns the successful sweep count.
fn sample_until_marker(
    stream: &mut TcpStream,
    unwinder: &mut InitializedPythonUnwinder,
    buffer: &mut Vec<u8>,
    marker: &[u8],
    mut check: impl FnMut(&[InterpreterResult]),
) -> usize {
    stream
        .set_read_timeout(Some(Duration::from_millis(1)))
        .expect("Failed to set poll timeout");
    let deadline = Instant::now() + ACCEPT_TIMEOUT;
    let mut ok_sweeps = 0;
    while !poll_for_marker(stream, buffer, marker) {
        assert!(
            Instant::now() < deadline,
            "timed out sampling while waiting for {:?}",
            String::from_utf8_lossy(marker)
        );
        if let Ok(trace) = unwinder.get_stack_trace() {
            ok_sweeps += 1;
            check(&trace);
        }
    }
    ok_sweeps
}

/// Churn two disjoint thread stacks through the cache and check that frames
/// from the first phase never appear in the second. CPython will often reuse
/// thread-state addresses here, but the test does not depend on the allocator
/// doing so in a particular run.
#[test]
fn test_thread_churn_no_cross_thread_cache_bleed() {
    // GIVEN
    let script = r#"
import socket, threading, time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def churn_a_leaf(deadline):
    while time.monotonic() < deadline:
        pass

def churn_a_entry(deadline):
    churn_a_leaf(deadline)

def churn_b_leaf(deadline):
    while time.monotonic() < deadline:
        pass

def churn_b_entry(deadline):
    churn_b_leaf(deadline)

def run_phase(entry, count):
    for _ in range(count):
        t = threading.Thread(target=entry, args=(time.monotonic() + 0.003,))
        t.start()
        t.join()

sock.sendall(b"phase_a\n")
sock.recv(16)
run_phase(churn_a_entry, 150)
sock.sendall(b"a_done\n")
sock.recv(16)
time.sleep(0.05)  # let the last A thread finish tearing down its tstate
run_phase(churn_b_entry, 150)
sock.sendall(b"b_done\n")
sock.recv(16)
"#;
    let (fixture, mut stream) = spawn_ready_python_fixture(script, b"phase_a\n")
        .expect("thread churn worker never became ready");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };
    let mut buffer = Vec::new();

    // WHEN
    // Phase A populates slots for short-lived threads.
    stream.write_all(b"go").expect("Write failed");
    let mut a_sightings = 0usize;
    let ok_sweeps_a = sample_until_marker(
        &mut stream,
        &mut unwinder,
        &mut buffer,
        b"a_done\n",
        |trace| {
            for interp in trace {
                for thread in &interp.threads {
                    let funcs = func_names(&thread.stack);
                    assert_no_funcs!(funcs, "churn_b_leaf", "churn_b_entry");
                    if funcs.contains(&"churn_a_leaf") {
                        a_sightings += 1;
                    }
                }
            }
        },
    );
    assert!(
        ok_sweeps_a >= 10,
        "sampler unhealthy during thread churn: only {ok_sweeps_a} successful phase-A sweeps"
    );
    assert!(
        a_sightings >= 3,
        "phase A assertions vacuous: saw churn_a_leaf only {a_sightings} times"
    );
    stream.write_all(b"k1").expect("Write failed");

    // WHEN
    // Phase B repeats the churn with a different call tree.
    let mut b_sightings = 0usize;
    let ok_sweeps_b = sample_until_marker(
        &mut stream,
        &mut unwinder,
        &mut buffer,
        b"b_done\n",
        |trace| {
            for interp in trace {
                for thread in &interp.threads {
                    let funcs = func_names(&thread.stack);
                    assert_no_funcs!(funcs, "churn_a_leaf", "churn_a_entry");
                    if funcs.contains(&"churn_b_leaf") {
                        b_sightings += 1;
                    }
                }
            }
        },
    );

    // THEN
    assert!(
        ok_sweeps_b >= 10,
        "sampler unhealthy during thread churn: only {ok_sweeps_b} successful sweeps"
    );
    assert!(
        b_sightings >= 3,
        "phase B assertions vacuous: saw churn_b_leaf only {b_sightings} times"
    );
    unwinder
        .get_stack_trace()
        .expect("sampler must stay healthy after thread churn");
    stream.write_all(b"k2").expect("Write failed");
}

/// Assert the phase invariant for one sweep of the generator test: no
/// function from `forbidden` may appear anywhere (those frames cannot exist
/// in this phase, so a sighting is stale cached data), and any frame
/// directly below `gen_fn` must come from this phase's call tree.
///
/// Live sampling can skip an unparseable frame, so `gen_fn` may appear above
/// any ancestor from the same phase. Cache-disabled sampling has the same shape.
fn assert_gen_phase(
    trace: &[InterpreterResult],
    allowed_parents: &[&str],
    forbidden: &[&str],
    sightings: &mut usize,
) {
    for interp in trace {
        for thread in &interp.threads {
            assert!(
                thread.incomplete_reason.is_none() || thread.stack.is_empty(),
                "incomplete cached walk must not publish partial frames"
            );
            let funcs = func_names(&thread.stack);
            for banned in forbidden {
                assert!(
                    !funcs.contains(banned),
                    "'{banned}' cannot be live in this phase; \
                     stale cached frames served. Got: {funcs:?}"
                );
            }
            if let Some(pos) = funcs.iter().position(|f| *f == "gen_fn") {
                *sightings += 1;
                if let Some(parent) = funcs.get(pos + 1) {
                    assert!(
                        allowed_parents.contains(parent),
                        "generator frame served with a wrong caller below it \
                         (allowed {allowed_parents:?}). Got: {funcs:?}"
                    );
                }
            }
        }
    }
}

/// One deterministic sweep at a sync point: the target thread is blocked in
/// `recv`, so a single walk suffices; retry only transient errors briefly.
fn sample_single_sweep(unwinder: &mut InitializedPythonUnwinder) -> Vec<InterpreterResult> {
    poll_with_backoff(4, || unwinder.get_stack_trace().ok()).expect("sample at a frozen sync point")
}

/// The YIELD_VALUE seq-bump leg, deterministically: a generator blocks at a
/// sync point inside its body and is resumed alternately by `func_a` and
/// `func_b`. Every yield unlinks the generator frame and every return hops
/// the bookmark down (gen, caller) with two seq bumps, so the next sample's
/// classify must count those pops exactly; a mishandled bump would splice
/// the previous resume's [gen_fn, other_caller, ...] prefix over the live
/// one. The stack is frozen at each sync, so the caller below `gen_fn` is
/// exact, with no live-sampling races. See the KNOWN DEFECT note at the end for
/// why the resumes currently classify as misses instead of reuses.
#[test]
fn test_generator_resumed_from_two_callers() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def sync(msg):
    sock.sendall(msg)
    sock.recv(16)

def gen_fn():
    while True:
        sync(b"in_gen")
        yield

g = gen_fn()

def func_a():
    next(g)

def func_b():
    next(g)

def cycle():
    for _ in range(4):
        func_a()
        func_b()

def main():
    cycle()

main()
sync(b"finished")
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };
    let (hits_before, partials_before, misses_before) = {
        let stats = unwinder
            .frame_cache_stats()
            .expect("frame cache must be enabled");
        (stats.hits, stats.partial_hits, stats.misses)
    };

    // WHEN
    // Eight resumes alternate callers while sampling is frozen at the sync point.
    for resume in 0..8 {
        let (expected, forbidden) = if resume % 2 == 0 {
            ("func_a", "func_b")
        } else {
            ("func_b", "func_a")
        };
        wait_for_signal(&mut stream, b"in_gen")
            .unwrap_or_else(|e| panic!("resume {resume}: missing in_gen sync: {e}"));
        let trace = sample_single_sweep(&mut unwinder);
        let mut found = false;
        for interp in &trace {
            for thread in &interp.threads {
                let funcs = func_names(&thread.stack);
                let Some(pos) = funcs.iter().position(|f| *f == "gen_fn") else {
                    continue;
                };
                found = true;
                assert_eq!(
                    funcs.get(pos + 1).copied(),
                    Some(expected),
                    "resume {resume}: generator frame must sit directly on \
                     '{expected}'. Got: {funcs:?}"
                );
                assert!(
                    !funcs.contains(&forbidden),
                    "resume {resume}: '{forbidden}' is not on the live stack; \
                     stale cached frames served. Got: {funcs:?}"
                );
                assert_has_funcs!(funcs, "cycle", "main");
            }
        }
        assert!(found, "resume {resume}: no sampled stack contains gen_fn");
        stream.write_all(b"ack").expect("Write failed");
    }
    wait_for_signal(&mut stream, b"finished").expect("missing finished sync");
    stream.write_all(b"done").expect("Write failed");

    // THEN
    // Every resume was classified (walk or reuse), and none of them
    // served a stale caller (asserted per-resume above).
    //
    // KNOWN DEFECT (2026-08-25, CPython v3.15.0rc1): the reuse leg can never
    // engage across a generator yield today, so these 8 samples classify as
    // 1x no_anchor + 7x seq_moved with zero hits/partial_hits. On resume,
    // `_PyEval_EvalFrameDefault` repoints the gen frame's `previous` at its
    // C-stack `_PyEntryFrame entry` shim (ceval.c:1237,1270-72), and
    // YIELD_VALUE's `_PyThreadState_UpdateLastProfiledFrame(tstate,
    // gen_frame, gen_frame->previous)` (bytecodes.c:1870) therefore parks
    // the bookmark on that C-stack address. The shim is popped by returning
    // from the C activation without a seq-bumping path, so the anchor freezes on
    // a dead address until the next store re-anchors it, and the next yield
    // kills it again. Correctness holds (SeqMoved forces a clean full walk);
    // only the reuse rate is lost. This assert stays valid if that leg is
    // ever fixed (the samples would classify as hits/partials instead).
    let stats = unwinder
        .frame_cache_stats()
        .expect("frame cache must be enabled");
    let classified = (stats.hits + stats.partial_hits + stats.misses)
        - (hits_before + partials_before + misses_before);
    assert!(
        classified >= 8,
        "expected all 8 frozen-stack samples to reach classification, got {classified} \
         (stats: {stats:?})"
    );
}

/// The same generator alternation at full speed: phase A resumes only from
/// `caller_a`, phase B only from `caller_b`, with the sampler free-running.
/// The phases are strictly ordered over the socket, so the other phase's
/// functions cannot legitimately appear in any sample. Any sighting is
/// stale cached data. The churn itself must surface in the cache stats as
/// either serves or refused stores (`top_moved`), never as bleed.
#[test]
fn test_generator_resume_churn_no_stale_caller() {
    // GIVEN
    let script = r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def gen_fn():
    x = 0
    while True:
        for _ in range(50):
            x += 1
        yield x

g = gen_fn()

def caller_a():
    next(g)

def caller_b():
    next(g)

def drive_a():
    for _ in range(1000000):
        caller_a()

def drive_b():
    for _ in range(1000000):
        caller_b()

sock.sendall(b"phase_a\n")
sock.recv(16)
drive_a()
sock.sendall(b"a_done\n")
sock.recv(16)
drive_b()
sock.sendall(b"b_done\n")
sock.recv(16)
"#;
    let (fixture, mut stream) = spawn_ready_python_fixture(script, b"phase_a\n")
        .expect("generator churn worker never became ready");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };
    let mut buffer = Vec::new();

    // WHEN
    // Phase A resumes the generator only from caller_a.
    stream.write_all(b"go").expect("Write failed");
    let mut gen_a_sightings = 0usize;
    sample_until_marker(
        &mut stream,
        &mut unwinder,
        &mut buffer,
        b"a_done\n",
        |trace| {
            assert_gen_phase(
                trace,
                &["caller_a", "drive_a", "<module>"],
                &["caller_b", "drive_b"],
                &mut gen_a_sightings,
            );
        },
    );
    stream.write_all(b"k1").expect("Write failed");

    // WHEN
    // Phase B resumes the same generator only from caller_b.
    let (served_before_b, top_moved_before_b) = {
        let stats = unwinder
            .frame_cache_stats()
            .expect("frame cache must be enabled");
        (
            stats.hits + stats.partial_hits,
            stats.cause(chronon::MissCause::TopMoved),
        )
    };
    let mut gen_b_sightings = 0usize;
    sample_until_marker(
        &mut stream,
        &mut unwinder,
        &mut buffer,
        b"b_done\n",
        |trace| {
            assert_gen_phase(
                trace,
                &["caller_b", "drive_b", "<module>"],
                &["caller_a", "drive_a"],
                &mut gen_b_sightings,
            );
        },
    );
    stream.write_all(b"k2").expect("Write failed");

    // THEN
    assert!(
        gen_a_sightings >= 3,
        "phase A assertions vacuous: saw gen_fn only {gen_a_sightings} times"
    );
    assert!(
        gen_b_sightings >= 3,
        "phase B assertions vacuous: saw gen_fn only {gen_b_sightings} times"
    );
    let stats = unwinder
        .frame_cache_stats()
        .expect("frame cache must be enabled");
    assert!(
        stats.cause(chronon::MissCause::WalkIncomplete) > 0,
        "generator churn did not exercise an incomplete cached walk"
    );
    assert!(
        stats.hits + stats.partial_hits > served_before_b
            || stats.cause(chronon::MissCause::TopMoved) > top_moved_before_b,
        "phase B left no trace in the cache stats: neither serves \
         ({served_before_b} -> {}) nor top-moved refusals ({top_moved_before_b} -> {})",
        stats.hits + stats.partial_hits,
        stats.cause(chronon::MissCause::TopMoved)
    );
}

#[test]
fn test_nested_generator_walks_retry_within_sample() {
    let script = r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def convert(obj):
    if isinstance(obj, list):
        return b"".join(convert(x) for x in obj)
    return b"x"

obj = 1
for _ in range(7):
    obj = [obj, obj, obj]

sock.sendall(b"ready\n")
sock.recv(16)
while True:
    convert(obj)
"#;
    let (fixture, mut stream) = spawn_ready_python_fixture(script, b"ready\n")
        .expect("nested generator worker never became ready");
    let config = UnwinderConfig {
        collect_stats: true,
        ..cached_unwinder_config()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("attach to nested generator worker");
    if lacks_frame_cache(&unwinder) {
        return;
    }
    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("initialize nested generator sampler");
    stream.write_all(b"go").expect("release generator worker");

    const SWEEPS: u64 = 2_000;
    let mut complete = 0;
    for _ in 0..SWEEPS {
        let Ok(trace) = unwinder.get_stack_trace() else {
            continue;
        };
        for interp in &trace {
            for thread in &interp.threads {
                assert!(thread.incomplete_reason.is_none() || thread.stack.is_empty());
                if thread.stack.is_empty() {
                    continue;
                }
                let names = func_names(&thread.stack);
                assert_eq!(names.last(), Some(&"<module>"), "{names:?}");
                complete += 1;
            }
        }
    }

    let cache_stats = unwinder.frame_cache_stats().expect("frame cache enabled");
    assert!(cache_stats.cause(chronon::MissCause::WalkIncomplete) > 0);
    let stats = unwinder.get_stats().expect("statistics enabled");
    let retries = stats.python_walk_retries;
    let recoveries = stats.python_walk_retry_recoveries;
    assert!(retries > 0, "no failed walk was retried");
    assert!(retries <= 7 * SWEEPS, "retry limit exceeded: {retries}");
    assert!(recoveries > 0, "no failed walk was recovered");
    assert!(
        recoveries <= retries,
        "more recoveries than retries: {recoveries} recoveries, {retries} retries"
    );
    assert!(complete > 10, "too few complete stacks: {complete}");
    let incomplete = stats
        .error_stats
        .get(chronon::SampleErrorKind::FrameChainIncomplete);
    assert!(
        incomplete + complete <= SWEEPS,
        "recovered walks counted as failed samples: {incomplete} failures, {complete} complete"
    );
}

/// Script for the exec()/code-churn test: a steady worker thread spins in a
/// three-deep call tree while the main thread compiles and runs thousands of
/// fresh throwaway code objects, forcing code-object-generation flushes.
/// Uses `{port}` replacement (not `format!`) because the Python code needs
/// literal braces.
const EXEC_CHURN_SCRIPT: &str = r#"
import socket, threading, time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

ready = threading.Event()

def steady_leaf(deadline):
    sock.sendall(b"steady_ready\n")
    ready.set()
    while time.monotonic() < deadline:
        pass

def steady_mid(deadline):
    steady_leaf(deadline)

def steady_entry(deadline):
    steady_mid(deadline)

worker = threading.Thread(target=steady_entry, args=(time.monotonic() + 60.0,))
worker.start()
ready.wait()
sock.recv(16)
for i in range(30000):
    src = "def tmp_fn_{}():\n    return {}\ntmp_fn_{}()".format(i, i, i)
    exec(compile(src, "<churn{}>".format(i), "exec"), {})
sock.sendall(b"churn_done\n")
sock.recv(16)
"#;

/// exec() churn creates and destroys code objects in a tight loop, bumping
/// the code-object generation and flushing the code cache between samples.
/// The steady worker's stacks must keep resolving to the right names and
/// file through every flush (interner id stability): no churn name may ever
/// leak into the worker's stack, and the frame order must stay intact.
#[test]
fn test_exec_code_churn_keeps_steady_worker_names() {
    // GIVEN
    let (fixture, mut stream) = spawn_ready_python_fixture(EXEC_CHURN_SCRIPT, b"steady_ready\n")
        .expect("steady worker never became ready");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };
    let invalidations_before = unwinder.code_table_stats().invalidations;
    let mut buffer = Vec::new();

    // WHEN
    stream.write_all(b"go").expect("Write failed");
    let mut steady_sightings = 0usize;
    sample_until_marker(
        &mut stream,
        &mut unwinder,
        &mut buffer,
        b"churn_done\n",
        |trace| {
            for interp in trace {
                for thread in &interp.threads {
                    let frames: Vec<(&str, &str)> = (&thread.stack)
                        .into_iter()
                        .map(|f| (f.func_name.as_ref(), f.file_name.as_ref()))
                        .collect();
                    let funcs: Vec<&str> = frames.iter().map(|(f, _)| *f).collect();
                    let Some(leaf) = funcs.iter().position(|f| *f == "steady_leaf") else {
                        continue;
                    };
                    steady_sightings += 1;
                    let mid = funcs
                        .iter()
                        .position(|f| *f == "steady_mid")
                        .unwrap_or_else(|| panic!("steady_mid missing: {funcs:?}"));
                    let entry = funcs
                        .iter()
                        .position(|f| *f == "steady_entry")
                        .unwrap_or_else(|| panic!("steady_entry missing: {funcs:?}"));
                    assert!(
                        leaf < mid && mid < entry,
                        "steady frames out of order: {funcs:?}"
                    );
                    assert!(
                        !funcs.iter().any(|f| f.starts_with("tmp_fn_")),
                        "exec-churn frame leaked into the steady worker's stack: {funcs:?}"
                    );
                    assert!(
                        frames[leaf].1.ends_with("test_script.py"),
                        "steady_leaf file name corrupted under code churn: {:?}",
                        frames[leaf].1
                    );
                }
            }
        },
    );
    stream.write_all(b"done").expect("Write failed");

    // THEN
    assert!(
        steady_sightings >= 10,
        "assertions vacuous: saw the steady worker only {steady_sightings} times"
    );
    assert!(
        unwinder.code_table_stats().invalidations > invalidations_before,
        "exec churn did not advance the observed code-object generation"
    );
}

const EVICTION_WORKER_COUNT: usize = 40;

/// Generate the Python script for the eviction-pressure test: 40 worker
/// threads, each parked in its own two-deep call tree so cross-thread
/// frame bleed is detectable by name.
fn eviction_pressure_script(port: u16) -> String {
    let mut script = format!(
        r#"
import socket, threading, time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

lock = threading.Lock()
deadline = time.monotonic() + 60.0
"#
    );
    for i in 0..EVICTION_WORKER_COUNT {
        script.push_str(&format!(
            r#"
def worker_leaf_{i}():
    with lock:
        sock.sendall(b'ready:{i}\n')
    while time.monotonic() < deadline:
        time.sleep(0.01)

def worker_entry_{i}():
    worker_leaf_{i}()
"#
        ));
    }
    script.push_str(&format!(
        r#"
threads = [threading.Thread(target=globals()['worker_entry_%d' % i])
           for i in range({EVICTION_WORKER_COUNT})]
for t in threads:
    t.start()
for t in threads:
    t.join()
"#
    ));
    script
}

/// 40 busy threads against the default 32 cache slots: more live threads
/// than slots must surface as eviction-pressure stats (evictions or refused
/// stores), never as sampling errors, and every thread's stack must stay
/// correct and unmixed on every sweep.
#[test]
fn test_eviction_pressure_forty_threads() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = eviction_pressure_script(port);
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let ready_signals: Vec<String> = (0..EVICTION_WORKER_COUNT)
        .map(|i| format!("ready:{i}\n"))
        .collect();
    let signal_refs: Vec<&[u8]> = ready_signals.iter().map(|s| s.as_bytes()).collect();
    wait_for_signals(&mut stream, &signal_refs).expect("all workers must report ready");

    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };
    let (hits_before, refused_before, evictions_before) = {
        let stats = unwinder
            .frame_cache_stats()
            .expect("frame cache must be enabled");
        (stats.hits, stats.evict_refused, stats.evictions)
    };

    // WHEN
    let mut seen_leaves = HashSet::new();
    for sweep in 0..6 {
        let trace = unwinder.get_stack_trace().unwrap_or_else(|e| {
            panic!("sweep {sweep} must stay healthy under eviction pressure: {e:?}")
        });
        for interp in &trace {
            for thread in &interp.threads {
                let funcs = func_names(&thread.stack);
                let mut workers_present: Vec<usize> = Vec::new();
                for i in 0..EVICTION_WORKER_COUNT {
                    let leaf = format!("worker_leaf_{i}");
                    let entry = format!("worker_entry_{i}");
                    let leaf_pos = funcs.iter().position(|&f| f == leaf);
                    let entry_pos = funcs.iter().position(|&f| f == entry);
                    if leaf_pos.is_some() || entry_pos.is_some() {
                        workers_present.push(i);
                    }
                    if let Some(lp) = leaf_pos {
                        let ep = entry_pos.unwrap_or_else(|| {
                            panic!("worker_leaf_{i} without worker_entry_{i}: {funcs:?}")
                        });
                        assert!(lp < ep, "worker {i} frames out of order: {funcs:?}");
                        seen_leaves.insert(i);
                    }
                }
                assert!(
                    workers_present.len() <= 1,
                    "frames from workers {workers_present:?} mixed in one stack: {funcs:?}"
                );
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // THEN
    assert_eq!(
        seen_leaves.len(),
        EVICTION_WORKER_COUNT,
        "every worker must be sampled correctly; missing: {:?}",
        (0..EVICTION_WORKER_COUNT)
            .filter(|i| !seen_leaves.contains(i))
            .collect::<Vec<_>>()
    );
    let stats = unwinder
        .frame_cache_stats()
        .expect("frame cache must be enabled");
    assert!(
        stats.evict_refused > refused_before || stats.evictions > evictions_before,
        "slot pressure must surface as evictions/evict_refused \
         (refused {refused_before} -> {}, evictions {evictions_before} -> {})",
        stats.evict_refused,
        stats.evictions
    );
    assert!(
        stats.hits > hits_before,
        "slotted threads must keep hitting under pressure (hits {hits_before} -> {})",
        stats.hits
    );
}

/// Below `MAX_WALK_FRAMES` (1536): cache-on and cache-off must both serve a
/// ~1400-deep stack with equivalent depth counts. Companion of
/// `test_cache_exhaustion`, closer to the walker's hard limit.
#[test]
fn test_deep_recursion_below_walk_limit_equivalence() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = recursion_script(port, 1400);
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let Some(mut unwinder_cached) = attach_cached(fixture.pid()) else {
        return;
    };

    // WHEN
    let frames_cached = sample_frames(
        &mut stream,
        &mut unwinder_cached,
        b"ready1",
        b"ack",
        &["recurse"],
    );
    drop(unwinder_cached);

    // WHEN
    let config_no_cache = UnwinderConfig::default();
    let unwinder_no_cache = create_unwinder_with_config_and_retry(fixture.pid(), config_no_cache)
        .expect("Failed to create non-cached unwinder");
    let mut unwinder_no_cache = unwinder_no_cache
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");
    let frames_no_cache = sample_frames(
        &mut stream,
        &mut unwinder_no_cache,
        b"ready2",
        b"done",
        &["recurse"],
    );

    // THEN
    let frames_cached = frames_cached.expect("frames_cached");
    let frames_no_cache = frames_no_cache.expect("frames_no_cache");
    let cached_count = frames_cached
        .iter()
        .filter(|frame| frame.is_func("recurse"))
        .count();
    let no_cache_count = frames_no_cache
        .iter()
        .filter(|frame| frame.is_func("recurse"))
        .count();
    assert_eq!(cached_count, 1401);
    assert_eq!(no_cache_count, cached_count);
}

fn assert_frame_limit_error(result: std::result::Result<Vec<InterpreterResult>, chronon::Error>) {
    let error = result.expect_err("over-limit frame walk must fail");
    let mut messages = vec![error.to_string()];
    let mut source = std::error::Error::source(&error);
    while let Some(error) = source {
        messages.push(error.to_string());
        source = error.source();
    }
    assert!(
        messages.windows(2).any(|pair| {
            pair[0] == "invalid Python frame stack"
                && pair[1] == "frame chain contains more than 1536 frames"
        }),
        "unexpected error chain: {messages:?}"
    );
}

/// Above `MAX_WALK_FRAMES` (1536): a ~1600-deep stack must be rejected the
/// same way with the cache on and off. Both walks hit the hard frame limit
/// and error out; neither mode may serve a stack the other rejects.
#[test]
fn test_deep_recursion_above_walk_limit_rejects_both() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = recursion_script(port, 1600);
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let Some(mut unwinder_cached) = attach_cached(fixture.pid()) else {
        return;
    };

    // WHEN
    // Phase 1 has the cache on with the thread parked 1600 frames deep.
    wait_for_signal(&mut stream, b"ready1").expect("ready1");
    let cached_first = unwinder_cached.get_stack_trace();
    let cached_second = unwinder_cached.get_stack_trace();
    stream.write_all(b"ack").expect("Write failed");
    drop(unwinder_cached);

    // WHEN
    // Phase 2 disables the cache with the same parked stack.
    let config_no_cache = UnwinderConfig::default();
    let unwinder_no_cache = create_unwinder_with_config_and_retry(fixture.pid(), config_no_cache)
        .expect("Failed to create non-cached unwinder");
    let mut unwinder_no_cache = unwinder_no_cache
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");
    wait_for_signal(&mut stream, b"ready2").expect("ready2");
    let uncached_first = unwinder_no_cache.get_stack_trace();
    let uncached_second = unwinder_no_cache.get_stack_trace();
    stream.write_all(b"done").expect("Write failed");

    // THEN
    assert_frame_limit_error(cached_first);
    assert_frame_limit_error(cached_second);
    assert_frame_limit_error(uncached_first);
    assert_frame_limit_error(uncached_second);
}

/// A cached tail cannot bypass the hard walk limit: cache a legal ~1400-frame
/// stack, then add ~200 fresh frames above its still-live leaf.
#[test]
fn test_cached_tail_cannot_exceed_walk_limit() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = growing_recursion_script(port, 1400, 200);
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let Some(mut unwinder) = attach_cached(fixture.pid()) else {
        return;
    };

    // WHEN
    let cached = sample_frames(&mut stream, &mut unwinder, b"ready1", b"ack", &["recurse"])
        .expect("initial stack should fit within the frame limit");
    wait_for_signal(&mut stream, b"ready2").expect("ready2");
    let over_limit = unwinder.get_stack_trace();
    stream.write_all(b"done").expect("Write failed");

    // THEN
    assert_eq!(
        cached
            .iter()
            .filter(|frame| frame.is_func("recurse"))
            .count(),
        1401
    );
    assert_frame_limit_error(over_limit);
}

use std::collections::HashMap;
use std::rc::Rc;

use chronon::UnwinderConfig;
use chronon_formats::collectors::binary_format::{LendingIterator, ProfileReader};
use chronon_formats::collectors::{BinaryCollector, Collector};
use chronon_unwind::FrameCacheConfig;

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
    let config = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: Some(FrameCacheConfig::default()),
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");

    // Skip test if frame cache not supported (Python < 3.15)
    if !unwinder.debug_offsets().thread_state.holds_gil.is_some() {
        eprintln!(
            "Skipping cache_hit_same_stack_reaches_binary_collector: Python {} lacks frame cache support",
            unwinder.debug_offsets().version_string()
        );
        return;
    }

    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");
    let expected = &["level1", "level2", "level3"];

    // WHEN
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
    let iter = frames1[1..]
        .iter()
        .zip(&frames2[1..])
        .zip(&frames3[1..])
        .enumerate();
    for (idx, ((f1, f2), f3)) in iter {
        let i = idx + 1;
        let pf1 = f1;
        let pf2 = f2;
        let pf3 = f3;
        assert!(
            Rc::ptr_eq(&pf1.func_name, &pf2.func_name),
            "Frame {}: samples 1-2 must have same func_name Rc (cache miss). {} vs {}",
            i,
            pf1.func_name,
            pf2.func_name
        );
        assert!(
            Rc::ptr_eq(&pf2.func_name, &pf3.func_name),
            "Frame {}: samples 2-3 must have same func_name Rc (cache miss). {} vs {}",
            i,
            pf2.func_name,
            pf3.func_name
        );
        assert!(
            Rc::ptr_eq(&pf1.file_name, &pf2.file_name),
            "Frame {i}: samples 1-2 must have same file_name Rc (cache miss)"
        );
        assert!(
            Rc::ptr_eq(&pf2.file_name, &pf3.file_name),
            "Frame {i}: samples 2-3 must have same file_name Rc (cache miss)"
        );
    }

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
        .finish(output)
        .expect("finish binary collector");

    let reader = ProfileReader::open(output).expect("open cached frame profile");
    let mut samples = reader.samples().expect("open cached frame samples");
    let sample = samples
        .next()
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
    let config = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: Some(FrameCacheConfig::default()),
            ..Default::default()
        },
        ..Default::default()
    };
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
    let config = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: Some(FrameCacheConfig::default()),
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");

    // Skip test if frame cache not supported (Python < 3.15)
    if !unwinder.debug_offsets().thread_state.holds_gil.is_some() {
        eprintln!(
            "Skipping test_cache_invalidation_on_return: Python {} lacks frame cache support",
            unwinder.debug_offsets().version_string()
        );
        return;
    }

    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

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
    let funcs_deep: Vec<_> = frames_deep
        .iter()
        .map(|frame| frame.func_name.as_ref())
        .collect();
    let funcs_shallow: Vec<_> = frames_shallow
        .iter()
        .map(|frame| frame.func_name.as_ref())
        .collect();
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
    let config = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: Some(FrameCacheConfig::default()),
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");

    // Skip test if frame cache not supported (Python < 3.15)
    if !unwinder.debug_offsets().thread_state.holds_gil.is_some() {
        eprintln!(
            "Skipping test_cache_invalidation_on_call: Python {} lacks frame cache support",
            unwinder.debug_offsets().version_string()
        );
        return;
    }

    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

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
    let funcs_before: Vec<_> = frames_before
        .iter()
        .map(|frame| frame.func_name.as_ref())
        .collect();
    let funcs_after: Vec<_> = frames_after
        .iter()
        .map(|frame| frame.func_name.as_ref())
        .collect();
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
    let config = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: Some(FrameCacheConfig::default()),
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");

    // Skip test if frame cache not supported (Python < 3.15)
    if !unwinder.debug_offsets().thread_state.holds_gil.is_some() {
        eprintln!(
            "Skipping test_partial_stack_reuse: Python {} lacks frame cache support",
            unwinder.debug_offsets().version_string()
        );
        return;
    }

    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

    // WHEN (phase 1)
    let frames_c = sample_frames(
        &mut stream,
        &mut unwinder,
        b"at_c",
        b"ack",
        &["func_a", "func_b", "func_c"],
    );

    // WHEN (phase 2)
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
    let funcs_c: Vec<_> = frames_c
        .iter()
        .map(|frame| frame.func_name.as_ref())
        .collect();
    let funcs_d: Vec<_> = frames_d
        .iter()
        .map(|frame| frame.func_name.as_ref())
        .collect();
    assert_has_funcs!(funcs_c, "func_a", "func_b", "func_c");
    assert_no_funcs!(funcs_c, "func_d");
    assert_has_funcs!(funcs_d, "func_a", "func_b", "func_d");
    assert_no_funcs!(funcs_d, "func_c");
}

#[test]
fn test_recursive_frames() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def recurse(n):
    if n <= 0:
        sock.sendall(b"sync1")
        sock.recv(16)
        sock.sendall(b"sync2")
        sock.recv(16)
    else:
        recurse(n - 1)

recurse(5)
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let config = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: Some(FrameCacheConfig::default()),
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");

    // Skip test if frame cache not supported (Python < 3.15)
    if !unwinder.debug_offsets().thread_state.holds_gil.is_some() {
        eprintln!(
            "Skipping test_recursive_frames: Python {} lacks frame cache support",
            unwinder.debug_offsets().version_string()
        );
        return;
    }

    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

    // WHEN
    let frames1 = sample_frames(&mut stream, &mut unwinder, b"sync1", b"ack", &["recurse"]);
    let frames2 = sample_frames(&mut stream, &mut unwinder, b"sync2", b"done", &["recurse"]);

    // THEN
    let frames1 = frames1.expect("frames1");
    let frames2 = frames2.expect("frames2");
    let recurse_count = frames1
        .iter()
        .filter(|f| f.func_name.as_ref() == "recurse")
        .count();
    assert_eq!(recurse_count, 6, "Should have 6 recursive frames");
    let recurse_count2 = frames2
        .iter()
        .filter(|f| f.func_name.as_ref() == "recurse")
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
    for (idx, (f1, f2)) in frames1[1..].iter().zip(&frames2[1..]).enumerate() {
        let i = idx + 1;
        let pf1 = f1;
        let pf2 = f2;
        assert!(
            Rc::ptr_eq(&pf1.func_name, &pf2.func_name),
            "Frame {i}: recursive frames must have same func_name Rc (cache miss)"
        );
        assert!(
            Rc::ptr_eq(&pf1.file_name, &pf2.file_name),
            "Frame {i}: recursive frames must have same file_name Rc (cache miss)"
        );
    }
}

#[test]
fn test_cache_vs_no_cache_equivalence() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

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

recurse(50)
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let config_cached = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: Some(FrameCacheConfig::default()),
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder_cached = create_unwinder_with_config_and_retry(fixture.pid(), config_cached)
        .expect("Failed to create cached unwinder");

    // Skip test if frame cache not supported (Python < 3.15)
    if !unwinder_cached
        .debug_offsets()
        .thread_state
        .holds_gil
        .is_some()
    {
        eprintln!(
            "Skipping test_cache_vs_no_cache_equivalence: Python {} lacks frame cache support",
            unwinder_cached.debug_offsets().version_string()
        );
        return;
    }

    let mut unwinder_cached = unwinder_cached
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

    // WHEN (phase 1)
    let frames_cached = sample_frames(
        &mut stream,
        &mut unwinder_cached,
        b"ready1",
        b"ack",
        &["recurse"],
    );
    drop(unwinder_cached);

    // WHEN (phase 2)
    let config_no_cache = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: None,
            ..Default::default()
        },
        ..Default::default()
    };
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
    let funcs_cached: Vec<_> = frames_cached
        .iter()
        .map(|frame| frame.func_name.as_ref())
        .collect();
    let funcs_no_cache: Vec<_> = frames_no_cache
        .iter()
        .map(|frame| frame.func_name.as_ref())
        .collect();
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
    let config = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: Some(FrameCacheConfig::default()),
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");

    // Skip test if frame cache not supported (Python < 3.15)
    if !unwinder.debug_offsets().thread_state.holds_gil.is_some() {
        eprintln!(
            "Skipping test_cache_per_thread_isolation: Python {} lacks frame cache support",
            unwinder.debug_offsets().version_string()
        );
        return;
    }

    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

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

#[test]
fn test_cache_exhaustion() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket
import sys

sys.setrecursionlimit(2000)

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

recurse(1100)
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let config_cached = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: Some(FrameCacheConfig::default()),
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder_cached = create_unwinder_with_config_and_retry(fixture.pid(), config_cached)
        .expect("Failed to create cached unwinder");

    // Skip test if frame cache not supported (Python < 3.15)
    if !unwinder_cached
        .debug_offsets()
        .thread_state
        .holds_gil
        .is_some()
    {
        eprintln!(
            "Skipping test_cache_exhaustion: Python {} lacks frame cache support",
            unwinder_cached.debug_offsets().version_string()
        );
        return;
    }

    let mut unwinder_cached = unwinder_cached
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

    // WHEN (phase 1)
    let frames_cached = sample_frames(
        &mut stream,
        &mut unwinder_cached,
        b"ready1",
        b"ack",
        &["recurse"],
    );
    drop(unwinder_cached);

    // WHEN (phase 2)
    let config_no_cache = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: None,
            ..Default::default()
        },
        ..Default::default()
    };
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
        .filter(|f| f.func_name.as_ref() == "recurse")
        .count();
    let no_cache_count = frames_no_cache
        .iter()
        .filter(|f| f.func_name.as_ref() == "recurse")
        .count();
    assert!(
        cached_count > 1000,
        "Should have >1000 recurse frames with cache, got {cached_count}"
    );
    assert!(
        no_cache_count > 1000,
        "Should have >1000 recurse frames without cache, got {no_cache_count}"
    );
    // Frame counts won't exceed i64::MAX
    let diff = (cached_count as i64 - no_cache_count as i64).abs();
    assert!(
        diff <= 10,
        "Cached and non-cached should have similar frame counts: {cached_count} vs {no_cache_count}"
    );
}

/// Cached mode starts with no stack chunks so full hits stay cheap. When
/// `max_frames: 1` forces a miss on the second call chain, the fallback walk
/// must snapshot chunks before parsing the current stack.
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
    let config = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: Some(FrameCacheConfig {
                max_threads: 32,
                max_frames: 1,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");

    if !unwinder.debug_offsets().thread_state.holds_gil.is_some() {
        eprintln!(
            "Skipping cache_miss_snapshots_stack_chunks_before_walking_chain: \
             Python {} lacks frame cache support",
            unwinder.debug_offsets().version_string()
        );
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

    let funcs_phase2: Vec<_> = phase2
        .iter()
        .map(|frame| frame.func_name.as_ref())
        .collect();

    assert_no_funcs!(
        funcs_phase2,
        "phase_one_leaf",
        "phase_one_mid",
        "phase_one_root"
    );
}

/// `max_frames: 1` clamps cached `addrs` to the top frame, so after
/// `deep_call()` returns and CPython advances `last_profiled_frame` to
/// `<module>`, the partial-hit lookup misses and the fallback walk fires.
/// The fallback must resume past the matched frame, not at it, or
/// `<module>` ends up duplicated in the result.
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
    let config = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            frame_cache: Some(FrameCacheConfig {
                max_threads: 32,
                max_frames: 1,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");

    if !unwinder.debug_offsets().thread_state.holds_gil.is_some() {
        eprintln!(
            "Skipping partial_hit_fallback_skips_matched_frame: \
             Python {} lacks frame cache support",
            unwinder.debug_offsets().version_string()
        );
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

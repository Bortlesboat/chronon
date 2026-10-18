use std::io::Write;

use chronon::{ThreadSelection, UnwinderConfig};

use super::support::*;

fn supports_subinterpreters() -> bool {
    std::process::Command::new(python_path())
        .args(["-c", "import _interpreters; _interpreters.create"])
        .output()
        .is_ok_and(|output| output.status.success())
}

fn all_interpreters_config() -> UnwinderConfig {
    let mut config = UnwinderConfig::default();
    config.python.subinterpreters = true;
    config
}

fn sample_with_stacks(
    mut sample: impl FnMut() -> Vec<chronon::InterpreterResult>,
) -> Vec<chronon::InterpreterResult> {
    // Even blocking samples can return status-only threads while a stop is
    // pending. Wait for frames, then let each test check their contents.
    poll_with_backoff(MAX_TRIES, || {
        let trace = sample();
        let pending = trace
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .any(|thread| thread.stack.is_empty());
        (!pending).then_some(trace)
    })
    .expect("thread stacks remained empty while waiting for sampling stops")
}

fn nested_interpreters() -> String {
    nested_interpreters_with_action("time.sleep(1000)")
}

fn nested_interpreters_with_action(action: &str) -> String {
    let chain = nested_interpreter_chain(action);
    format!("{chain}\nthread = threading.Thread(target=main_worker)\nthread.start()\nthread.join()")
}

fn nested_interpreter_chain(action: &str) -> String {
    let inner = format!(
        r#"
import socket, time
def inner_worker():
    sentinel = 303
    sock = socket.create_connection(('localhost', {{port}}))
    sock.sendall(b'ready')
    {action}
inner_worker()
"#
    );
    let outer = format!(
        r#"
import _interpreters as interpreters
def outer_worker():
    sentinel = 202
    inner = interpreters.create()
    interpreters.exec(inner, {inner:?})
outer_worker()
"#
    );
    format!(
        r#"
import _interpreters as interpreters
import threading
def main_worker():
    sentinel = 101
    outer = interpreters.create()
    interpreters.exec(outer, {outer:?})
"#
    )
}

#[test]
fn nested_interpreters_produce_one_stack_per_os_thread() {
    if !supports_subinterpreters() {
        return;
    }
    let (fixture, _stream) = spawn_ready_python_fixture(&nested_interpreters(), b"ready").unwrap();
    for (native, blocking) in [(false, false), (false, true), (true, true)] {
        let mut sampler = chronon::Sampler::attach(
            fixture.pid(),
            chronon::SamplingOptions {
                subinterpreters: true,
                native,
                blocking,
                ..Default::default()
            },
        )
        .unwrap();
        let trace = sample_with_stacks(|| sampler.sample().unwrap());
        let threads: Vec<_> = trace
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .collect();
        let tids: std::collections::HashSet<_> =
            threads.iter().map(|thread| thread.thread_id).collect();
        assert_eq!(threads.len(), 2);
        assert_eq!(tids.len(), threads.len());
        let thread =
            find_thread_with_frame(&trace, |name| name == "inner_worker").unwrap_or_else(|| {
                panic!("missing inner_worker, native={native}, blocking={blocking}: {trace:#?}")
            });
        let names: Vec<_> = thread
            .stack
            .iter_all()
            .map(|frame| frame.func_name().to_owned())
            .collect();
        let positions: Vec<_> = ["inner_worker", "outer_worker", "main_worker"]
            .iter()
            .map(|name| {
                assert_eq!(
                    names.iter().filter(|value| value.as_str() == *name).count(),
                    1
                );
                names.iter().position(|value| value == name).unwrap()
            })
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{names:?}"
        );
        assert_eq!(
            thread
                .stack
                .iter_all()
                .any(|frame| matches!(frame, chronon::FrameRef::Native(_))),
            native
        );
    }
}

#[test]
fn repeated_subinterpreter_samples_reuse_code_and_frame_caches() {
    if !supports_subinterpreters() {
        return;
    }
    let (fixture, _stream) = spawn_ready_python_fixture(&nested_interpreters(), b"ready").unwrap();
    let mut config = all_interpreters_config();
    config.python.frame_cache = Some(Default::default());
    let mut unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .unwrap()
        .init(ThreadSelection::AllThreads)
        .unwrap();
    unwinder.get_stack_trace().unwrap();
    let misses = unwinder.code_table_stats().misses;
    let hits = unwinder.code_table_stats().hits;
    let invalidations = unwinder.code_table_stats().invalidations;
    for _ in 0..3 {
        let trace = unwinder.get_stack_trace().unwrap();
        let names: Vec<_> = trace
            .iter()
            .flat_map(|interp| &interp.threads)
            .flat_map(|thread| thread.stack.iter_all())
            .map(|frame| frame.func_name().to_owned())
            .collect();
        for name in ["inner_worker", "outer_worker", "main_worker"] {
            assert_eq!(
                names.iter().filter(|value| value.as_str() == name).count(),
                1
            );
        }
    }
    assert_eq!(unwinder.code_table_stats().misses, misses);
    assert_eq!(unwinder.code_table_stats().invalidations, invalidations);
    assert!(unwinder.code_table_stats().hits > hits);
    if let Some(stats) = unwinder.frame_cache_stats() {
        assert!(
            stats.hits >= 4,
            "each of the four thread states should reuse frames: {stats:?}"
        );
    }
}

#[test]
fn dump_includes_all_interpreters_without_an_option() {
    if !supports_subinterpreters() {
        return;
    }
    let (fixture, _stream) = spawn_ready_python_fixture(&nested_interpreters(), b"ready").unwrap();
    let pid = fixture.pid().to_string();
    for native in [false, true] {
        let mut args = vec!["dump", "--pid", &pid, "--no-source"];
        if native {
            args.push("--native");
        }
        let output = crate::common::run_chronon(&args);
        let text = crate::common::combined_output(&output);
        assert!(output.status.success(), "{text}");
        for name in ["main_worker", "outer_worker", "inner_worker"] {
            assert!(text.contains(name), "dump omitted {name}: {text}");
        }
    }
}

#[test]
fn dump_does_not_change_sampling_interpreter_selection() {
    if !supports_subinterpreters() {
        return;
    }
    let (fixture, _stream) = spawn_ready_python_fixture(&nested_interpreters(), b"ready").unwrap();
    let config = UnwinderConfig::default();
    let mut unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .unwrap()
        .init(ThreadSelection::AllThreads)
        .unwrap();
    for _ in 0..2 {
        let trace = unwinder.get_stack_trace().unwrap();
        assert_eq!(trace.len(), 1);
        assert_eq!(trace[0].interpreter_id, 0);
        let names: Vec<_> = trace[0]
            .threads
            .iter()
            .flat_map(|thread| thread.stack.iter_all())
            .map(|frame| frame.func_name().to_owned())
            .collect();
        assert!(names.iter().any(|name| name == "main_worker"));
        assert!(!names
            .iter()
            .any(|name| name == "outer_worker" || name == "inner_worker"));

        let dump = unwinder.get_dump_stack_trace().unwrap();
        let names: Vec<_> = dump
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .flat_map(|thread| thread.thread_info.stack.iter_all())
            .map(|frame| frame.func_name().to_owned())
            .collect();
        for name in ["main_worker", "outer_worker", "inner_worker"] {
            assert!(names.iter().any(|value| value == name), "{names:?}");
        }
    }
}

#[test]
fn default_capture_excludes_subinterpreter_frames() {
    if !supports_subinterpreters() {
        return;
    }
    let (fixture, _stream) = spawn_ready_python_fixture(&nested_interpreters(), b"ready").unwrap();
    for native in [false, true] {
        let mut sampler = chronon::Sampler::attach(
            fixture.pid(),
            chronon::SamplingOptions {
                native,
                blocking: native,
                ..Default::default()
            },
        )
        .unwrap();
        let trace = sample_with_stacks(|| sampler.sample().unwrap());
        assert_eq!(trace.len(), 1);
        assert_eq!(trace[0].interpreter_id, 0);
        let names: Vec<_> = trace[0]
            .threads
            .iter()
            .flat_map(|thread| thread.stack.iter_all())
            .map(|frame| frame.func_name().to_owned())
            .collect();
        assert!(names.iter().any(|name| name == "main_worker"));
        assert!(!names
            .iter()
            .any(|name| name == "inner_worker" || name == "outer_worker"));
    }
}

#[test]
fn main_os_thread_can_include_nested_interpreters() {
    if !supports_subinterpreters() {
        return;
    }
    let script = format!(
        "{}\nmain_worker()",
        nested_interpreter_chain("time.sleep(1000)")
    );
    let (fixture, _stream) = spawn_ready_python_fixture(&script, b"ready").unwrap();
    let mut unwinder =
        create_unwinder_with_config_and_retry(fixture.pid(), all_interpreters_config())
            .unwrap()
            .init(ThreadSelection::MainThread)
            .unwrap();
    let trace = unwinder.get_stack_trace().unwrap();
    let threads: Vec<_> = trace
        .iter()
        .flat_map(|interpreter| &interpreter.threads)
        .collect();
    assert_eq!(threads.len(), 1);
    #[cfg(target_os = "linux")]
    assert_eq!(threads[0].thread_id.as_u64(), fixture.pid() as u64);
    assert!(threads[0]
        .stack
        .iter_all()
        .any(|frame| frame.func_name() == "inner_worker"));
}

#[test]
fn gil_holder_is_reported_in_its_own_interpreter() {
    if !supports_subinterpreters() {
        return;
    }
    for kind in ["legacy", "isolated"] {
        let (listener, port) = create_server_socket_ephemeral();
        let code = format!(
            r#"
import socket
def sub_worker():
    sock = socket.create_connection(('localhost', {port}))
    sock.sendall(b'ready')
    value = 0
    while True:
        value += 1
sub_worker()
"#
        );
        let fixture = PythonFixture::spawn_script(&format!(
            r#"
import _interpreters, threading
sub = _interpreters.create('{kind}')
thread = threading.Thread(target=_interpreters.exec, args=(sub, {code:?}))
thread.start()
thread.join()
"#
        ));
        let mut stream = accept_with_timeout(&listener).unwrap();
        wait_for_signal(&mut stream, b"ready").unwrap();
        let mut config = all_interpreters_config();
        config.profiling.set_mode(chronon::ProfilingMode::Gil);
        let mut unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
            .unwrap()
            .init(ThreadSelection::OnlyActive)
            .unwrap();
        let mut found = false;
        for _ in 0..100 {
            for interpreter in unwinder.get_stack_trace().unwrap() {
                for thread in interpreter.threads {
                    if thread
                        .stack
                        .iter_all()
                        .any(|frame| frame.func_name() == "sub_worker")
                    {
                        assert_eq!(interpreter.interpreter_id, 1, "{kind}");
                        found = true;
                    }
                }
            }
            if found {
                break;
            }
        }
        assert!(found, "missing GIL holder in {kind} interpreter");
    }
}

#[test]
fn interpreter_discovery_tracks_creation_and_destruction() {
    if !supports_subinterpreters() {
        return;
    }
    let (listener, port) = create_server_socket_ephemeral();
    let fixture = PythonFixture::spawn_script(&format!(
        r#"
import socket
import _interpreters as interpreters
sock = socket.create_connection(('localhost', {port}))
sock.sendall(b'ready')
sock.recv(1)
sub = interpreters.create()
sock.sendall(b'created')
sock.recv(1)
interpreters.destroy(sub)
sock.sendall(b'destroyed')
sock.recv(1)
"#
    ));
    let mut stream = accept_with_timeout(&listener).unwrap();
    wait_for_signal(&mut stream, b"ready").unwrap();
    let mut unwinder =
        create_unwinder_with_config_and_retry(fixture.pid(), all_interpreters_config())
            .unwrap()
            .init(ThreadSelection::AllThreads)
            .unwrap();
    assert_eq!(unwinder.get_stack_trace().unwrap().len(), 1);
    stream.write_all(b"+").unwrap();
    wait_for_signal(&mut stream, b"created").unwrap();
    assert_eq!(unwinder.get_stack_trace().unwrap().len(), 2);
    // Attach while the subinterpreter is the list head, then remove that head.
    let mut attached =
        create_unwinder_with_config_and_retry(fixture.pid(), all_interpreters_config())
            .unwrap()
            .init(ThreadSelection::AllThreads)
            .unwrap();
    stream.write_all(b"-").unwrap();
    wait_for_signal(&mut stream, b"destroyed").unwrap();
    for unwinder in [&mut unwinder, &mut attached] {
        let trace = unwinder.get_stack_trace().unwrap();
        assert_eq!(trace.len(), 1);
        assert_eq!(trace[0].interpreter_id, 0);
    }
}

#[test]
fn nested_interpreter_locals_stay_with_their_frames() {
    if !supports_subinterpreters() {
        return;
    }
    let (fixture, _stream) = spawn_ready_python_fixture(&nested_interpreters(), b"ready").unwrap();
    for native in [false, true] {
        let mut config = all_interpreters_config();
        config.profiling.blocking = true;
        config.native.enabled = native;
        config.python.locals = Some(chronon::LocalRenderMode::Normal);
        let trace = if native {
            let mut unwinder = chronon::HybridUnwinder::attach_with_config(fixture.pid(), config)
                .unwrap()
                .init(ThreadSelection::AllThreads)
                .unwrap();
            sample_with_stacks(|| unwinder.get_stack_trace().unwrap())
        } else {
            let mut unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
                .unwrap()
                .init(ThreadSelection::AllThreads)
                .unwrap();
            sample_with_stacks(|| unwinder.get_stack_trace().unwrap())
        };
        let thread = find_thread_with_frame(&trace, |name| name == "inner_worker")
            .unwrap_or_else(|| panic!("missing locals inner_worker, native={native}: {trace:#?}"));
        let frames: Vec<_> = thread
            .stack
            .iter_all()
            .filter_map(|frame| frame.as_python())
            .filter(|frame| !frame.is_synthetic())
            .collect();
        let locals = thread.python_frame_locals.as_ref().unwrap();
        assert_eq!(frames.len(), locals.len());
        for (name, value) in [
            ("inner_worker", "303"),
            ("outer_worker", "202"),
            ("main_worker", "101"),
        ] {
            let index = frames
                .iter()
                .position(|frame| frame.func_name.as_ref() == name)
                .unwrap();
            let binding = locals[index]
                .variables()
                .iter()
                .find(|binding| binding.name().value.equals_str("sentinel"))
                .unwrap();
            let mut formatter = crate::value_render::Formatter::new(false, 1 << 20, 1 << 20);
            let rendered = formatter.value(binding.value(), usize::MAX);
            assert!(!formatter.exhausted(), "{name}, native={native}");
            assert_eq!(rendered.styled, value, "{name}, native={native}");
        }
    }
}

#[test]
fn nested_interpreters_support_pending_native_stops() {
    if !supports_subinterpreters() {
        return;
    }
    let (fixture, _stream) = spawn_ready_python_fixture(&nested_interpreters(), b"ready").unwrap();
    let mut config = all_interpreters_config();
    config.native.enabled = true;
    config.native.include_native_threads = true;
    let mut unwinder = chronon::HybridUnwinder::attach_with_config(fixture.pid(), config)
        .unwrap()
        .init(ThreadSelection::AllThreads)
        .unwrap();
    let trace = poll_with_backoff(MAX_TRIES, || {
        let trace = unwinder.get_stack_trace().ok()?;
        find_frame_in_trace(&trace, |name| name == "inner_worker").then_some(trace)
    })
    .expect("nested native stack never became available");
    let threads: Vec<_> = trace
        .iter()
        .flat_map(|interpreter| &interpreter.threads)
        .collect();
    let tids: std::collections::HashSet<_> =
        threads.iter().map(|thread| thread.thread_id).collect();
    assert_eq!(threads.len(), tids.len());
    assert_eq!(threads.len(), 2);
    let nested = find_thread_with_frame(&trace, |name| name == "inner_worker").unwrap();
    assert!(nested
        .stack
        .iter_all()
        .any(|frame| matches!(frame, chronon::FrameRef::Native(_))));
}

#[test]
fn repeated_interpreter_lifetimes_do_not_reuse_frames() {
    if !supports_subinterpreters() {
        return;
    }
    let (control_listener, control_port) = create_server_socket_ephemeral();
    let (worker_listener, worker_port) = create_server_socket_ephemeral();
    let worker = format!(
        r#"
import socket
def worker_GENERATION():
    sock = socket.create_connection(('localhost', {worker_port}))
    sock.sendall(b'ready')
    sock.recv(1)
worker_GENERATION()
"#
    );
    let fixture = PythonFixture::spawn_script(&format!(
        r#"
import _interpreters, socket, threading
control = socket.create_connection(('localhost', {control_port}))
control.sendall(b'ready')
for generation in range(8):
    control.recv(1)
    sub = _interpreters.create()
    code = {worker:?}.replace('GENERATION', str(generation))
    thread = threading.Thread(target=_interpreters.exec, args=(sub, code))
    thread.start()
    thread.join()
    _interpreters.destroy(sub)
    control.sendall(b'destroyed')
control.recv(1)
"#
    ));
    let mut control = accept_with_timeout(&control_listener).unwrap();
    wait_for_signal(&mut control, b"ready").unwrap();
    let mut unwinder =
        create_unwinder_with_config_and_retry(fixture.pid(), all_interpreters_config())
            .unwrap()
            .init(ThreadSelection::AllThreads)
            .unwrap();
    for generation in 0..8 {
        control.write_all(b"+").unwrap();
        let mut worker = accept_with_timeout(&worker_listener).unwrap();
        wait_for_signal(&mut worker, b"ready").unwrap();
        let trace = unwinder.get_stack_trace().unwrap();
        let workers: Vec<_> = trace
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .flat_map(|thread| thread.stack.iter_all())
            .map(|frame| frame.func_name().to_owned())
            .filter(|name| name.starts_with("worker_"))
            .collect();
        assert_eq!(workers, [format!("worker_{generation}")]);
        worker.write_all(b"-").unwrap();
        wait_for_signal(&mut control, b"destroyed").unwrap();
        let trace = unwinder.get_stack_trace().unwrap();
        assert_eq!(trace.len(), 1);
        assert_eq!(trace[0].interpreter_id, 0);
    }
}

#[test]
fn active_thread_selection_does_not_depend_on_profiling_mode() {
    if !supports_subinterpreters() {
        return;
    }
    let (fixture, _stream) = spawn_ready_python_fixture(&nested_interpreters(), b"ready").unwrap();
    for subinterpreters in [false, true] {
        let mut config = UnwinderConfig::default();
        config.python.subinterpreters = subinterpreters;
        assert!(!config.profiling.skip_non_matching_threads);
        let mut unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
            .unwrap()
            .init(ThreadSelection::OnlyActive)
            .unwrap();
        for _ in 0..5 {
            for thread in unwinder
                .get_stack_trace()
                .unwrap()
                .iter()
                .flat_map(|interpreter| &interpreter.threads)
            {
                assert!(
                    thread.status.contains(chronon::ThreadStatus::HAS_GIL),
                    "inactive thread returned, subinterpreters={subinterpreters}"
                );
            }
        }
    }
}

#[test]
fn native_all_threads_can_include_excluded_subinterpreter_workers() {
    if !supports_subinterpreters() {
        return;
    }
    let (listener, port) = create_server_socket_ephemeral();
    let code = format!(
        r#"
import socket, threading, time
def sub_only_worker():
    sock = socket.create_connection(('localhost', {port}))
    sock.sendall(b'ready')
    time.sleep(1000)
thread = threading.Thread(target=sub_only_worker)
thread.start()
thread.join()
"#
    );
    let fixture = PythonFixture::spawn_script(&format!(
        r#"
import _interpreters, threading
sub = _interpreters.create()
thread = threading.Thread(target=_interpreters.exec, args=(sub, {code:?}))
thread.start()
thread.join()
"#
    ));
    let mut stream = accept_with_timeout(&listener).unwrap();
    wait_for_signal(&mut stream, b"ready").unwrap();
    for (subinterpreters, native_all, expected_threads) in
        [(false, false, 2), (false, true, 3), (true, true, 3)]
    {
        let mut config = UnwinderConfig::default();
        config.python.subinterpreters = subinterpreters;
        config.profiling.blocking = true;
        config.native.enabled = true;
        config.native.include_native_threads = native_all;
        let mut unwinder = chronon::HybridUnwinder::attach_with_config(fixture.pid(), config)
            .unwrap()
            .init(ThreadSelection::AllThreads)
            .unwrap();
        let trace = sample_with_stacks(|| unwinder.get_stack_trace().unwrap());
        let threads: Vec<_> = trace
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .collect();
        let tids: std::collections::HashSet<_> =
            threads.iter().map(|thread| thread.thread_id).collect();
        assert_eq!(threads.len(), expected_threads);
        assert_eq!(tids.len(), expected_threads);
        let has_sub_worker = find_frame_in_trace(&trace, |name| name == "sub_only_worker");
        assert_eq!(
            has_sub_worker, subinterpreters,
            "subinterpreters={subinterpreters}, native_all={native_all}: {trace:#?}"
        );
        if !subinterpreters && native_all {
            assert_eq!(
                threads
                    .iter()
                    .filter(|thread| !thread.stack.is_empty()
                        && thread
                            .stack
                            .iter_all()
                            .all(|frame| matches!(frame, chronon::FrameRef::Native(_))))
                    .count(),
                1
            );
        }
    }
}

#[test]
fn independent_interpreter_chains_do_not_mix_frames() {
    if !supports_subinterpreters() {
        return;
    }
    let (first_listener, first_port) = create_server_socket_ephemeral();
    let (second_listener, second_port) = create_server_socket_ephemeral();
    let chain = |port: u16, suffix| {
        format!(
            "{}\nmain_worker()",
            nested_interpreter_chain("time.sleep(1000)")
        )
        .replace("{port}", &port.to_string())
        .replace("_worker", suffix)
    };
    let first = chain(first_port, "_worker_first");
    let second = chain(second_port, "_worker_second");
    let fixture = PythonFixture::spawn_script(&format!(
        r#"
import threading
first = threading.Thread(target=exec, args=({first:?}, {{}}))
second = threading.Thread(target=exec, args=({second:?}, {{}}))
first.start()
second.start()
first.join()
second.join()
"#
    ));
    let mut first = accept_with_timeout(&first_listener).unwrap();
    let mut second = accept_with_timeout(&second_listener).unwrap();
    wait_for_signal(&mut first, b"ready").unwrap();
    wait_for_signal(&mut second, b"ready").unwrap();
    for native in [false, true] {
        let mut sampler = chronon::Sampler::attach(
            fixture.pid(),
            chronon::SamplingOptions {
                subinterpreters: true,
                native,
                blocking: true,
                ..Default::default()
            },
        )
        .unwrap();
        for sample in 0..3 {
            let trace = sample_with_stacks(|| sampler.sample().unwrap());
            assert_eq!(trace.len(), 5);
            let threads: Vec<_> = trace
                .iter()
                .flat_map(|interpreter| &interpreter.threads)
                .collect();
            let tids: std::collections::HashSet<_> =
                threads.iter().map(|thread| thread.thread_id).collect();
            assert_eq!(threads.len(), 3);
            assert_eq!(tids.len(), 3);
            for (own, other) in [("first", "second"), ("second", "first")] {
                let inner = format!("inner_worker_{own}");
                let thread =
                    find_thread_with_frame(&trace, |name| name == inner).unwrap_or_else(|| {
                        panic!("missing {inner}, native={native}, sample={sample}: {trace:#?}")
                    });
                for function in ["inner", "outer", "main"] {
                    let expected = format!("{function}_worker_{own}");
                    let excluded = format!("{function}_worker_{other}");
                    assert_eq!(
                        thread
                            .stack
                            .iter_all()
                            .filter(|frame| frame.func_name() == expected)
                            .count(),
                        1
                    );
                    assert!(!thread
                        .stack
                        .iter_all()
                        .any(|frame| frame.func_name() == excluded));
                }
            }
        }
    }
}

#[test]
fn exception_mode_keeps_the_selected_interpreter_call_chain() {
    if !supports_subinterpreters() || !supports_exception_detection() {
        return;
    }
    for exception_in_sub in [false, true] {
        let (listener, port) = create_server_socket_ephemeral();
        let call = if exception_in_sub {
            "try:\n    raise ValueError('sub')\nexcept ValueError:\n    leaf_worker()"
        } else {
            "leaf_worker()"
        };
        let code = format!(
            r#"
import socket, time
def leaf_worker():
    sock = socket.create_connection(('localhost', {port}))
    sock.sendall(b'ready')
    time.sleep(1000)
{call}
"#
        );
        let call = if exception_in_sub {
            format!("_interpreters.exec(sub, {code:?})")
        } else {
            format!("try:\n        raise ValueError('main')\n    except ValueError:\n        _interpreters.exec(sub, {code:?})")
        };
        let fixture = PythonFixture::spawn_script(&format!(
            r#"
import _interpreters, threading
sub = _interpreters.create()
def driver():
    {call}
thread = threading.Thread(target=driver)
thread.start()
thread.join()
"#
        ));
        let mut stream = accept_with_timeout(&listener).unwrap();
        wait_for_signal(&mut stream, b"ready").unwrap();
        for subinterpreters in [false, true] {
            for native in [false, true] {
                let mut sampler = chronon::Sampler::attach(
                    fixture.pid(),
                    chronon::SamplingOptions {
                        subinterpreters,
                        native,
                        blocking: true,
                        mode: chronon::ProfilingMode::Exception,
                        ..Default::default()
                    },
                )
                .unwrap();
                let trace = sample_with_stacks(|| sampler.sample().unwrap());
                let threads: Vec<_> = trace
                    .iter()
                    .flat_map(|interpreter| &interpreter.threads)
                    .collect();
                assert_eq!(
                    threads.len(),
                    usize::from(subinterpreters || !exception_in_sub)
                );
                if let Some(thread) = threads.first() {
                    assert!(thread.status.contains(chronon::ThreadStatus::HAS_EXCEPTION));
                    assert!(
                        thread
                            .stack
                            .iter_all()
                            .any(|frame| frame.func_name() == "driver"),
                        "missing driver, native={native}, subinterpreters={subinterpreters}, exception_in_sub={exception_in_sub}: {trace:#?}"
                    );
                    assert_eq!(
                        thread
                            .stack
                            .iter_all()
                            .any(|frame| frame.func_name() == "leaf_worker"),
                        subinterpreters
                    );
                }
            }
        }
    }
}

#[test]
fn nested_native_capture_resumes_threads_when_the_callback_fails() {
    if !supports_subinterpreters() {
        return;
    }
    let script = nested_interpreters_with_action(
        "sock.recv(1)\n    sock.sendall(b'done')\n    time.sleep(1000)",
    );
    let (fixture, mut stream) = spawn_ready_python_fixture(&script, b"ready").unwrap();
    let mut config = all_interpreters_config();
    config.native.enabled = true;
    config.profiling.blocking = true;
    let mut unwinder = chronon::HybridUnwinder::attach_with_config(fixture.pid(), config)
        .unwrap()
        .init(ThreadSelection::AllThreads)
        .unwrap();
    let result = poll_with_backoff(MAX_TRIES, || {
        let mut pending = false;
        let result = unwinder.for_each_thread_sample(|sample| {
            pending |= matches!(
                sample.stop_state,
                chronon_unwind::ThreadStopState::Pending(_)
            );
            if sample
                .frames
                .iter_all()
                .any(|frame| frame.func_name() == "inner_worker")
            {
                return Err(chronon_unwind::Error::InvalidData(
                    "callback failure".into(),
                ));
            }
            Ok(())
        });
        // Pending stops can emit status-only events before the callback has frames.
        (result.is_err() || !pending).then_some(result)
    })
    .expect("sampling stops remained pending before the callback could fail");
    assert!(
        matches!(&result, Err(chronon_unwind::Error::InvalidData(message)) if message == "callback failure"),
        "unexpected callback result: {result:?}"
    );
    stream.write_all(b"+").unwrap();
    wait_for_signal(&mut stream, b"done").unwrap();
    assert!(unwinder.get_stack_trace().is_ok());
}
